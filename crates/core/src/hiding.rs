//! Secrets hidden from providers. Each secret in a request is replaced by a placeholder
//! of the same format: the part that identifies the kind of secret stays, and the rest
//! is derived from the secret with a keyed hash. Once found, a secret is hidden wherever
//! it appears, in this request and in later ones. The answers get the secrets back, also
//! when a placeholder is split over the chunks of a stream.

use std::collections::HashMap;
use std::ops::Range;
use std::pin::Pin;
use std::sync::{LazyLock, OnceLock, PoisonError, RwLock};
use std::task::{Context, Poll, ready};
use std::time::SystemTime;

use aho_corasick::{AhoCorasick, MatchKind};
use bytes::Bytes;
use futures_core::Stream;
use regex::bytes::{Regex, RegexBuilder};
use ring::hmac;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use slopfarm_types::TEXT_FIELDS;
use slopfarm_upstream::Chunks;

use crate::journal::{Store, all, first, millis, time};
use crate::secret::random_hex;

/// How a placeholder spells the secret part.
#[derive(Debug, Clone, Copy)]
enum Spelling {
    /// Characters of this alphabet.
    Of(&'static [u8]),
    /// A digit for a digit and a letter for a letter of the same case, from those that
    /// every alphabet of keys that the secret fits has, such as hex or bech32;
    /// everything else stays.
    Shape,
}

use Spelling::{Of, Shape};

const B62: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64URL: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
const HEX: &[u8] = b"0123456789abcdef";
const UPPER: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// The alphabets that keys are written in: hex, base32 and bech32 in either case,
/// base58 and base62.
const ALPHABETS: [&[u8]; 8] = [
    HEX,
    b"0123456789ABCDEF",
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567",
    b"abcdefghijklmnopqrstuvwxyz234567",
    b"qpzry9x8gf2tvdw0s3jn54khce6mua7l",
    b"QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L",
    b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz",
    B62,
];

/// The kinds of secrets; the file describes its format.
const CATALOG: &str = include_str!("secrets.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    allowlist: Allowlist,
    kind: Vec<KindSpec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Allowlist {
    regexes: Vec<String>,
    stopwords: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KindSpec {
    name: String,
    pattern: String,
    alphabet: Option<String>,
    #[serde(default)]
    keywords: Vec<String>,
    entropy: Option<f64>,
    #[serde(default)]
    allowlist: Vec<String>,
}

/// The least length of a secret, in characters outside its words. Shorter ones, and their
/// placeholders, are in ordinary words and names.
const LEAST: usize = 8;

/// A word of a name, in one case or camelCase in any script, maybe with a number:
/// `module`, `API`, `hashedPassword`, `Kennwörter` or `v2`.
const WORD: &str = r"(?:\p{Ll}+|\p{Lu}+|\p{Ll}*(?:\p{Lu}\p{Ll}+)+)[0-9]{0,4}";
static WHOLE_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("^{WORD}$")).expect("valid"));
static LEADING_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("^{WORD}[_./:-]+")).expect("valid"));

/// How many characters of a secret are outside its words, which name it rather than hide
/// anything, such as `T19VSG` in `module__T19VSG__variable`.
fn random(secret: &str) -> usize {
    (secret.split(['_', '-', '.', '/', ':']))
        .filter(|part| !WHOLE_WORD.is_match(part.as_bytes()))
        .map(|part| part.chars().count())
        .sum()
}

/// The words that start a secret, each with the separators after it, such as `online_`, up
/// to a third of it. The placeholder of a secret spelled by its shape keeps them, as a
/// key's prefix; a key of an alphabet is random from its first character.
fn prefix(secret: &[u8]) -> usize {
    let mut end = 0;
    while let Some(word) = LEADING_WORD.find(&secret[end..]) {
        if (end + word.end()) * 3 > secret.len() {
            break;
        }
        end += word.end();
    }
    end
}

/// A secret in a text: where it is, the kind that found it, and its pieces in it
/// unescaped. The text between the pieces, such as the marker of OpenAI keys, stays.
type Part<'a> = (Range<usize>, Option<&'a Kind>, Vec<Range<usize>>);

#[derive(Debug)]
struct Kind {
    name: String,
    pattern: Regex,
    spelling: Spelling,
    /// The groups of the secret.
    groups: Vec<usize>,
    /// Words of which a text needs one for the kind to apply: their places among the
    /// keywords of all kinds.
    keywords: Vec<usize>,
    /// The least Shannon entropy of a secret, in bits per character.
    entropy: Option<f64>,
    /// Values that are no secrets.
    allowlist: Vec<Regex>,
}

/// A pattern as gitleaks writes them, for ASCII.
fn compile(pattern: &str) -> Regex {
    RegexBuilder::new(pattern)
        .unicode(false)
        .build()
        .expect("the patterns are valid")
}

impl Kind {
    /// The kind that `spec` describes; its keywords join `keywords`, those of all kinds.
    fn new(spec: KindSpec, keywords: &mut Vec<String>) -> Self {
        let pattern = compile(&spec.pattern);
        let secret = |name: &str| {
            name.strip_prefix('s')
                .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
        };
        let groups = pattern
            .capture_names()
            .enumerate()
            .filter(|(_, name)| name.is_some_and(secret))
            .map(|(group, _)| group)
            .collect();
        let spelling = match spec.alphabet.as_deref() {
            None => Shape,
            Some("b62") => Of(B62),
            Some("b64") => Of(B64),
            Some("b64url") => Of(B64URL),
            Some("hex") => Of(HEX),
            Some("upper") => Of(UPPER),
            Some("letters") => Of(LETTERS),
            Some(other) => panic!("kind {}: unknown alphabet {other}", spec.name),
        };
        Self {
            name: spec.name,
            pattern,
            spelling,
            groups,
            keywords: (spec.keywords.iter())
                .map(|word| {
                    let word = word.to_ascii_lowercase();
                    keywords.iter().position(|known| *known == word).unwrap_or_else(|| {
                        keywords.push(word);
                        keywords.len() - 1
                    })
                })
                .collect(),
            entropy: spec.entropy,
            allowlist: spec.allowlist.iter().map(|r| compile(r)).collect(),
        }
    }

    /// Whether the kind looks at a text that holds the keywords `seen`. As in gitleaks, a
    /// kind with keywords looks only at text with one of them, which is much cheaper to
    /// find than a match of its pattern.
    fn looks_at(&self, seen: &[bool]) -> bool {
        self.keywords.is_empty() || self.keywords.iter().any(|&keyword| seen[keyword])
    }
}

/// Hides secrets and remembers every placeholder it made.
#[derive(Debug)]
pub(crate) struct Secrets {
    key: hmac::Key,
    kinds: Vec<Kind>,
    /// Finds the keywords of all kinds in a text at once, in any case.
    keywords: AhoCorasick,
    /// Values that are no secrets, whatever kind finds them.
    allowlist: Vec<Regex>,
    stopwords: Vec<String>,
    known: RwLock<Known>,
    store: Store,
}

/// Every secret hidden so far, with its placeholder.
#[derive(Debug, Default)]
struct Known {
    /// Each placeholder with its secret.
    secrets: HashMap<String, String>,
    /// Each secret with its placeholder.
    placeholders: HashMap<String, String>,
    /// Finds the secrets in a text; made again after a change.
    finder: OnceLock<AhoCorasick>,
}

impl Known {
    /// Adds a placeholder. A secret keeps the first placeholder it got.
    fn insert(&mut self, placeholder: String, secret: String) {
        self.placeholders
            .entry(secret.clone())
            .or_insert_with(|| placeholder.clone());
        self.secrets.insert(placeholder, secret);
        self.finder = OnceLock::new();
    }

    fn len(&self) -> usize {
        self.secrets.len()
    }

    /// Finds the secrets and placeholders known before in a text.
    fn finder(&self) -> &AhoCorasick {
        self.finder.get_or_init(|| {
            AhoCorasick::builder()
                .match_kind(MatchKind::LeftmostLongest)
                .build(self.placeholders.keys().chain(self.secrets.keys()))
                .expect("the secrets fit an automaton")
        })
    }
}

/// A secret that providers saw only as its placeholder.
#[derive(Debug, Clone, PartialEq)]
pub struct HiddenSecret {
    pub kind: String,
    pub secret: String,
    pub placeholder: String,
    /// When it was first hidden.
    pub at: SystemTime,
}

/// The tables of hidden secrets: `settings` with the key, and `secrets`.
impl Store {
    /// The key that placeholders of hidden secrets derive from, made on first use.
    async fn hiding_key(&self) -> Result<String, turso::Error> {
        let conn = self.connect()?;
        let existing: Option<String> = first(&conn, "SELECT value FROM settings WHERE name = 'hiding_key'", ()).await?;
        if let Some(key) = existing {
            return Ok(key);
        }
        let key = random_hex(32).map_err(|e| turso::Error::Error(format!("no randomness for a key: {e}")))?;
        conn.execute(
            "INSERT INTO settings (name, value) VALUES ('hiding_key', ?1)",
            (key.as_str(),),
        )
        .await?;
        Ok(key)
    }

    /// The secrets hidden so far, with their placeholders, oldest first.
    pub async fn hidden_secrets(&self) -> Result<Vec<HiddenSecret>, turso::Error> {
        let secret = |row: &turso::Row| {
            Ok(HiddenSecret {
                kind: row.get(0)?,
                secret: row.get(1)?,
                placeholder: row.get(2)?,
                at: time(row.get(3)?),
            })
        };
        let sql = "SELECT kind, secret, placeholder, at FROM secrets ORDER BY at";
        all(&self.connect()?, sql, (), secret).await
    }

    /// Forgets placeholders, of values that are no secrets.
    async fn forget(&self, placeholders: impl IntoIterator<Item = &String>) -> Result<(), turso::Error> {
        let conn = self.connect()?;
        for placeholder in placeholders {
            (conn.execute("DELETE FROM secrets WHERE placeholder = ?1", (placeholder.as_str(),))).await?;
        }
        Ok(())
    }

    /// Remembers a placeholder and the secret it hides.
    async fn remember(&self, kind: &str, placeholder: &str, secret: &str) -> Result<(), turso::Error> {
        self.connect()?
            .execute(
                "INSERT OR IGNORE INTO secrets (placeholder, secret, kind, at) VALUES (?1, ?2, ?3, ?4)",
                (placeholder, secret, kind, millis(SystemTime::now())),
            )
            .await?;
        Ok(())
    }
}

/// The placeholders of one request, with their secrets.
#[derive(Debug, Clone, Default)]
pub(crate) struct Hidden(HashMap<String, String>);

impl Secrets {
    /// The key and the placeholders made so far, from the database. What it remembers
    /// that is no secret by the rules of the kind that found it, such as a word or code, it
    /// forgets; every secret keeps its placeholder.
    pub(crate) async fn load(store: Store) -> Result<Self, turso::Error> {
        let key = store.hiding_key().await?;
        let catalog: Catalog = toml::from_str(CATALOG).expect("the catalog is valid");
        let mut keywords = Vec::new();
        let kinds = (catalog.kind.into_iter())
            .map(|spec| Kind::new(spec, &mut keywords))
            .collect();
        let mut secrets = Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, key.as_bytes()),
            kinds,
            keywords: (AhoCorasick::builder().ascii_case_insensitive(true))
                .build(&keywords)
                .expect("the keywords fit an automaton"),
            allowlist: catalog.allowlist.regexes.iter().map(|r| compile(r)).collect(),
            stopwords: catalog.allowlist.stopwords,
            known: RwLock::default(),
            store,
        };
        let (kept, forgotten): (Vec<_>, Vec<_>) =
            (secrets.store.hidden_secrets().await?.into_iter()).partition(|hidden| {
                match secrets.kinds.iter().find(|kind| kind.name == hidden.kind) {
                    // A secret of pieces was judged without the text between them.
                    Some(kind) if kind.groups.len() > 1 => true,
                    Some(kind) => secrets.is_secret(kind, &hidden.secret),
                    None => secrets.may_be_secret(&hidden.secret),
                }
            });
        if !forgotten.is_empty() {
            tracing::info!(
                count = forgotten.len(),
                "forgetting remembered values that are no secrets"
            );
            secrets
                .store
                .forget(forgotten.iter().map(|hidden| &hidden.placeholder))
                .await?;
        }
        let known = secrets.known.get_mut().unwrap_or_else(PoisonError::into_inner);
        for hidden in kept {
            known.insert(hidden.placeholder, hidden.secret);
        }
        Ok(secrets)
    }

    /// Replaces the secrets in a request by their placeholders.
    pub(crate) fn hide<T: Serialize + DeserializeOwned>(&self, request: &mut T) -> Result<Hidden, serde_json::Error> {
        let mut hidden = Hidden::default();
        let mut value = serde_json::to_value(&*request)?;
        if self.hide_value(&mut value, &mut hidden) {
            *request = serde_json::from_value(value)?;
        }
        Ok(hidden)
    }

    /// Replaces the secrets in a JSON body, such as an update of a stored completion.
    pub(crate) fn hide_body(&self, body: Bytes) -> Bytes {
        rewrite_body(body, |value| self.hide_value(value, &mut Hidden::default()))
    }

    /// Puts back the secret of every placeholder ever made, for answers that are not
    /// to one request, such as stored completions.
    pub(crate) fn reveal_body(&self, body: Bytes) -> Bytes {
        let mut every = Hidden::default();
        for (placeholder, secret) in &self.known.read().unwrap_or_else(PoisonError::into_inner).secrets {
            every.insert(placeholder, secret);
        }
        rewrite_body(body, |value| rewrite(value, |text| every.reveal_text(text)))
    }

    /// Hides the secrets of a value. A secret is hidden in every text, so when one is
    /// new, the value is hidden again from the start, as the next request will be.
    fn hide_value(&self, value: &mut Value, hidden: &mut Hidden) -> bool {
        let original = value.clone();
        let known = || self.known.read().unwrap_or_else(PoisonError::into_inner).len();
        let before = known();
        let changed = rewrite(value, |text| self.hide_text(text, hidden));
        if known() == before {
            return changed;
        }
        *value = original;
        rewrite(value, |text| self.hide_text(text, hidden))
    }

    /// The text with placeholders instead of its secrets, if it has any.
    fn hide_text(&self, text: &str, hidden: &mut Hidden) -> Option<String> {
        let parts = self.parts(text, &self.known.read().unwrap_or_else(PoisonError::into_inner));
        if parts.is_empty() {
            return None;
        }
        let placeholders = parts
            .into_iter()
            .map(|(range, kind, pieces)| {
                let spelled = &text[range.clone()];
                let placeholder = self.placeholder(kind, &unescaped(spelled), &pieces, hidden);
                (range, respell(spelled, &placeholder))
            })
            .collect();
        Some(splice(text, placeholders))
    }

    /// Which keywords of the kinds a text holds, by their places.
    fn keywords(&self, text: &str) -> Vec<bool> {
        let mut seen = vec![false; self.keywords.patterns_len()];
        for found in self.keywords.find_overlapping_iter(text) {
            seen[found.pattern().as_usize()] = true;
        }
        seen
    }

    /// The secrets of a text, without overlaps, each with the kind that found it.
    /// Of overlapping secrets the earlier kind wins, unless the later secret holds the
    /// earlier one and has letters or digits outside its match: then the earlier kind
    /// found only a piece of it, as `prefixed_key` finds the start of
    /// `DB_PASSWORD=pw_…!…`. Secrets and placeholders known before come last, without
    /// a kind, so they count whatever they look like, and win over the secrets they hold,
    /// such as a placeholder's rest after a start that looks like a word. A placeholder
    /// that comes back is never a piece.
    fn parts(&self, text: &str, known: &Known) -> Vec<Part<'_>> {
        let seen = self.keywords(text);
        let read = &Unescaped::new(text);
        let alphanumeric = |range: Range<usize>| {
            text.as_bytes()[range]
                .iter()
                .filter(|b| b.is_ascii_alphanumeric())
                .count()
        };
        // Each secret with its kind, its pieces in the unescaped text and the match it
        // comes from.
        let found = self.kinds.iter().filter(|kind| kind.looks_at(&seen)).flat_map(|kind| {
            kind.pattern.captures_iter(&read.bytes).map(move |captures| {
                let mut pieces: Vec<Range<usize>> = (kind.groups.iter())
                    .filter_map(|&group| captures.get(group))
                    .map(|m| m.range())
                    .collect();
                if let (Shape, Some(first)) = (kind.spelling, pieces.first_mut()) {
                    first.start += prefix(&read.bytes[first.clone()]);
                }
                (Some(kind), pieces, captures.get_match().range())
            })
        });
        let known_before = (known.finder())
            .find_iter(&read.bytes)
            .map(|m| (None, vec![m.range()], m.range()));
        let mut parts: Vec<(Part, Range<usize>)> = Vec::new();
        for (kind, pieces, matched) in found.chain(known_before) {
            let (Some(first), Some(last)) = (pieces.first(), pieces.last()) else {
                continue;
            };
            let span = first.start..last.end;
            let range = read.in_text(span.clone());
            if !text.is_char_boundary(range.start) || !text.is_char_boundary(range.end) {
                continue;
            }
            let overlaps = |other: &Range<usize>| range.start < other.end && other.start < range.end;
            let matched = read.in_text(matched);
            let free = parts
                .iter()
                .filter(|((other, ..), _)| overlaps(other))
                .all(|((other, ..), of)| {
                    !known.secrets.contains_key(&unescaped(&text[other.clone()]))
                        && range.start <= other.start
                        && other.end <= range.end
                        && (kind.is_none()
                            || alphanumeric(range.clone())
                                > alphanumeric(range.start.max(of.start)..range.end.min(of.end)))
                });
            let secret: String = (pieces.iter())
                .map(|piece| String::from_utf8_lossy(&read.bytes[piece.clone()]))
                .collect();
            let counts = kind.is_none_or(|kind| self.is_secret(kind, &secret));
            if free && counts {
                parts.retain(|((other, ..), _)| !overlaps(other));
                let pieces = (pieces.iter())
                    .map(|piece| piece.start - span.start..piece.end - span.start)
                    .collect();
                parts.push(((range, kind, pieces), matched));
            }
        }
        parts.sort_by_key(|((range, ..), _)| range.start);
        parts.into_iter().map(|(part, _)| part).collect()
    }

    /// Whether a value that a kind found is a secret rather than, say, a number or the
    /// name of a variable.
    fn is_secret(&self, kind: &Kind, secret: &str) -> bool {
        self.may_be_secret(secret)
            && kind.entropy.is_none_or(|least| entropy(secret) >= least)
            && !kind.allowlist.iter().any(|r| r.is_match(secret.as_bytes()))
    }

    /// Whether a value may be a secret, whatever kind finds it: one of at least 8
    /// characters outside its words, with a letter, and on no list of values that are
    /// none.
    fn may_be_secret(&self, secret: &str) -> bool {
        let lower = secret.to_ascii_lowercase();
        random(secret) >= LEAST
            && secret.chars().any(char::is_alphabetic)
            && !self.allowlist.iter().any(|r| r.is_match(secret.as_bytes()))
            && !self.stopwords.iter().any(|stopword| lower.contains(stopword.as_str()))
    }

    /// The placeholder of a secret, which the database remembers: its pieces replaced,
    /// the text between them kept. A secret known before keeps its placeholder, whatever
    /// kind finds it now; only such a secret has no kind.
    fn placeholder(&self, kind: Option<&Kind>, secret: &str, pieces: &[Range<usize>], hidden: &mut Hidden) -> String {
        let mut known = self.known.write().unwrap_or_else(PoisonError::into_inner);
        // A placeholder that comes back, as in the history of a conversation, stays.
        if let Some(original) = known.secrets.get(secret) {
            hidden.insert(secret, original);
            return secret.to_owned();
        }
        let placeholder = match known.placeholders.get(secret) {
            Some(placeholder) => placeholder.clone(),
            None => {
                let kind = kind.expect("a secret without a kind is known");
                let derived = (pieces.iter())
                    .map(|piece| (piece.clone(), derive(&self.key, kind, &secret[piece.clone()])))
                    .collect();
                let placeholder = splice(secret, derived);
                known.insert(placeholder.clone(), secret.to_owned());
                tracing::debug!(kind = kind.name, "hiding a new secret");
                let stored = (
                    self.store.clone(),
                    kind.name.clone(),
                    placeholder.clone(),
                    secret.to_owned(),
                );
                tokio::spawn(async move {
                    let (store, kind, placeholder, secret) = stored;
                    if let Err(error) = store.remember(&kind, &placeholder, &secret).await {
                        tracing::error!(%error, kind, "cannot store a hidden secret");
                    }
                });
                placeholder
            }
        };
        hidden.insert(&placeholder, secret);
        placeholder
    }
}

/// The placeholder of a secret: its characters derived from an HMAC-SHA256 stream over
/// the kind and the secret, spelled as the kind spells them.
fn derive(key: &hmac::Key, kind: &Kind, secret: &str) -> String {
    let mut stream = Vec::with_capacity(secret.len() + 32);
    for block in 0u32.. {
        if stream.len() >= secret.len() {
            break;
        }
        let mut mac = hmac::Context::with_key(key);
        mac.update(&block.to_be_bytes());
        mac.update(kind.name.as_bytes());
        mac.update(&[0]);
        mac.update(secret.as_bytes());
        stream.extend_from_slice(mac.sign().as_ref());
    }
    let pick = |set: &[u8], byte: u8| char::from(set[usize::from(byte) % set.len()]);
    // The letters and digits that every alphabet the secret fits has, so that the
    // placeholder fits the one it is written in. The secret's own letters would give
    // away a short one.
    let used: Vec<u8> = secret.bytes().filter(u8::is_ascii_alphanumeric).collect();
    let fits: Vec<&[u8]> = (ALPHABETS.into_iter())
        .filter(|alphabet| used.iter().all(|b| alphabet.contains(b)))
        .collect();
    let shared = |class: fn(&u8) -> bool| -> Vec<u8> {
        (B62.iter().copied())
            .filter(|c| class(c) && fits.iter().all(|alphabet| alphabet.contains(c)))
            .collect()
    };
    let (digits, lower, upper) = (
        shared(u8::is_ascii_digit),
        shared(u8::is_ascii_lowercase),
        shared(u8::is_ascii_uppercase),
    );
    // A `\u` escape of JSON text, such as `\u00fc`, is not undone and stays one: the
    // characters of the escape still to come.
    let mut escape = 0u8;
    secret
        .char_indices()
        .zip(stream)
        .map(|((at, c), byte)| {
            if escape == 0 && secret[at..].starts_with("\\u") {
                escape = 6;
            }
            let escaped = escape > 0;
            escape = escape.saturating_sub(1);
            match kind.spelling {
                Of(alphabet) => pick(alphabet, byte),
                Shape if escaped => c,
                Shape if c.is_ascii_digit() => pick(&digits, byte),
                Shape if c.is_ascii_lowercase() => pick(&lower, byte),
                Shape if c.is_ascii_uppercase() => pick(&upper, byte),
                Shape => c,
            }
        })
        .collect()
}

/// The Shannon entropy of a text, in bits per character.
fn entropy(text: &str) -> f64 {
    let mut counts = [0u32; 256];
    for b in text.bytes() {
        counts[usize::from(b)] += 1;
    }
    let len = text.len() as f64;
    counts
        .iter()
        .filter(|&&count| count > 0)
        .map(|&count| {
            let p = f64::from(count) / len;
            -p * p.log2()
        })
        .sum()
}

/// A text as the kinds read it: with the escapes of JSON text undone, so that in tool call
/// arguments `\n` breaks a line and `\"` quotes a value, as in the file they write.
struct Unescaped {
    bytes: Vec<u8>,
    /// The places in `bytes` of the escapes undone.
    escapes: Vec<usize>,
}

impl Unescaped {
    fn new(text: &str) -> Self {
        let mut read = Self {
            bytes: Vec::with_capacity(text.len()),
            escapes: Vec::new(),
        };
        let mut bytes = text.as_bytes().iter();
        while let Some(&byte) = bytes.next() {
            let undone = match (byte, bytes.as_slice().first()) {
                (b'\\', Some(b'n')) => b'\n',
                (b'\\', Some(b'r')) => b'\r',
                (b'\\', Some(b't')) => b'\t',
                (b'\\', Some(b'b')) => 0x08,
                (b'\\', Some(b'f')) => 0x0c,
                (b'\\', Some(&quoted @ (b'"' | b'\\' | b'/'))) => quoted,
                _ => {
                    read.bytes.push(byte);
                    continue;
                }
            };
            bytes.next();
            read.escapes.push(read.bytes.len());
            read.bytes.push(undone);
        }
        read
    }

    /// Where a range of `bytes` is in the text.
    fn in_text(&self, range: Range<usize>) -> Range<usize> {
        let place = |at: usize| at + self.escapes.partition_point(|&escape| escape < at);
        place(range.start)..place(range.end)
    }
}

/// A text with the escapes of JSON text undone, as the kinds read it. A secret and its
/// placeholder are kept so, to be the same in every spelling.
fn unescaped(text: &str) -> String {
    String::from_utf8(Unescaped::new(text).bytes).expect("the escapes undone are ASCII")
}

/// A placeholder spelled as its secret is in a text: with an escape where the secret has
/// one and the placeholder keeps its character.
fn respell(spelled: &str, placeholder: &str) -> String {
    let read = Unescaped::new(spelled);
    if read.escapes.is_empty() {
        return placeholder.to_owned();
    }
    let secret = String::from_utf8_lossy(&read.bytes);
    let mut escapes = read.escapes.iter().peekable();
    let mut out = String::with_capacity(spelled.len());
    for ((at, kept), c) in secret.char_indices().zip(placeholder.chars()) {
        if escapes.next_if_eq(&&at).is_some() && kept == c {
            out.push('\\');
            out.push(match c {
                '\n' => 'n',
                '\r' => 'r',
                '\t' => 't',
                '\x08' => 'b',
                '\x0c' => 'f',
                c => c,
            });
        } else {
            out.push(c);
        }
    }
    out
}

/// A text with the ranges replaced; the ranges are sorted and do not overlap.
fn splice(text: &str, replacements: Vec<(Range<usize>, String)>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (range, replacement) in replacements {
        out.push_str(&text[at..range.start]);
        out.push_str(&replacement);
        at = range.end;
    }
    out.push_str(&text[at..]);
    out
}

/// Where a string is in a JSON value. Array elements with an `index` go by it, so that
/// a choice or a tool call has the same path in every chunk.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Step {
    Key(String),
    Index(u64),
    Position(usize),
}

/// Rewrites the strings of a JSON value but data; true if one changed.
fn rewrite(value: &mut Value, mut f: impl FnMut(&str) -> Option<String>) -> bool {
    let mut changed = false;
    walk(value, &mut Vec::new(), &mut |_, text| {
        if let Some(new) = f(text).filter(|new| new != text) {
            *text = new;
            changed = true;
        }
    });
    changed
}

/// A JSON body rewritten by `f`, which tells if it changed it; the body as it was if not.
fn rewrite_body(body: Bytes, f: impl FnOnce(&mut Value) -> bool) -> Bytes {
    let Ok(mut value) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    if !f(&mut value) {
        return body;
    }
    serde_json::to_vec(&value).map_or(body, Bytes::from)
}

/// Calls `f` with every string of a value but URLs, binary data, names, ids and the
/// names and patterns of JSON schemas: images are fetched by their URL as it is, base64
/// data is no text, and the rest names things the provider must find as they are, such
/// as a tool, a tool call, a file or the properties of an object.
fn walk(value: &mut Value, path: &mut Vec<Step>, f: &mut impl FnMut(&[Step], &mut String)) {
    match value {
        Value::String(text) if !data_url(text) => f(path, text),
        Value::Array(items) => {
            for (position, item) in items.iter_mut().enumerate() {
                let step = item
                    .get("index")
                    .and_then(Value::as_u64)
                    .map_or(Step::Position(position), Step::Index);
                path.push(step);
                walk(item, path, f);
                path.pop();
            }
        }
        Value::Object(fields) => {
            for (key, item) in fields {
                let skipped = match key.as_str() {
                    "required" => true,
                    "url" | "data" | "file_data" | "data_base64" | "name" | "id" | "$ref" | "pattern" => {
                        item.is_string()
                    }
                    key => key.ends_with("_id") && item.is_string(),
                };
                if skipped {
                    continue;
                }
                path.push(Step::Key(key.clone()));
                walk(item, path, f);
                path.pop();
            }
        }
        _ => {}
    }
}

/// Whether a text is a base64 data URL, such as `data:image/png;base64,…`.
fn data_url(text: &str) -> bool {
    text.strip_prefix("data:")
        .and_then(|rest| rest.split_once(','))
        .is_some_and(|(media, _)| media.ends_with(";base64") && !media.contains(char::is_whitespace))
}

/// Appends text to the string at a path, making the path if needed.
fn append(value: &mut Value, path: &[Step], text: &str) {
    let Some((step, rest)) = path.split_first() else {
        match value {
            Value::String(existing) => existing.push_str(text),
            other => *other = Value::String(text.to_owned()),
        }
        return;
    };
    let next = match step {
        Step::Key(key) => {
            if !value.is_object() {
                *value = json!({});
            }
            let Value::Object(fields) = value else { return };
            fields.entry(key.clone()).or_insert(Value::Null)
        }
        Step::Index(index) => {
            if !value.is_array() {
                *value = json!([]);
            }
            let Value::Array(items) = value else { return };
            let at = items
                .iter()
                .position(|item| item.get("index").and_then(Value::as_u64) == Some(*index));
            let at = at.unwrap_or_else(|| {
                items.push(json!({ "index": index }));
                items.len() - 1
            });
            &mut items[at]
        }
        Step::Position(position) => match value.get_mut(*position) {
            Some(item) => item,
            None => return,
        },
    };
    append(next, rest, text);
}

impl Hidden {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Adds a placeholder with its secret, also as JSON text spells them, such as in the
    /// arguments of a tool call.
    fn insert(&mut self, placeholder: &str, secret: &str) {
        let json = |text: &str| {
            let quoted = Value::from(text).to_string();
            quoted[1..quoted.len() - 1].to_owned()
        };
        self.0.insert(json(placeholder), json(secret));
        self.0.insert(placeholder.to_owned(), secret.to_owned());
    }

    /// Puts the secrets back into a whole answer.
    pub(crate) fn reveal<T: Serialize + DeserializeOwned>(&self, answer: &mut T) {
        if self.is_empty() {
            return;
        }
        let Ok(mut value) = serde_json::to_value(&*answer) else {
            return;
        };
        if rewrite(&mut value, |text| self.reveal_text(text))
            && let Ok(revealed) = serde_json::from_value(value)
        {
            *answer = revealed;
        }
    }

    /// The text with the secrets back, if it has placeholders.
    pub(crate) fn reveal_text(&self, text: &str) -> Option<String> {
        let mut revealed: Option<String> = None;
        for (placeholder, secret) in &self.0 {
            let current = revealed.as_deref().unwrap_or(text);
            if current.contains(placeholder.as_str()) {
                revealed = Some(current.replace(placeholder.as_str(), secret));
            }
        }
        revealed
    }

    /// Where streamed text can be cut without splitting a placeholder: before its
    /// longest end that begins one, but never inside a whole placeholder.
    fn cut(&self, text: &str) -> usize {
        let whole = self
            .0
            .keys()
            .filter_map(|placeholder| text.rfind(placeholder.as_str()).map(|at| at + placeholder.len()))
            .max()
            .unwrap_or(0);
        let mut cut = text.len();
        for placeholder in self.0.keys() {
            let begun = (1..placeholder.len().min(text.len() - whole + 1))
                .rev()
                .filter(|&len| placeholder.is_char_boundary(len))
                .find(|&len| text.ends_with(&placeholder[..len]));
            if let Some(len) = begun {
                cut = cut.min(text.len() - len);
            }
        }
        cut
    }
}

/// A stream with the secrets put back, also where a chunk ends in part of a placeholder.
pub(crate) struct Revealed<T> {
    chunks: Chunks<T>,
    hidden: Hidden,
    /// The end of each streamed text that may begin a placeholder, by its path.
    held: HashMap<Vec<Step>, String>,
    /// The latest chunk, the model for a last chunk with held text.
    last: Option<Value>,
    done: bool,
}

impl<T> Revealed<T> {
    pub(crate) fn new(chunks: Chunks<T>, hidden: Hidden) -> Self {
        Self {
            chunks,
            hidden,
            held: HashMap::new(),
            last: None,
            done: false,
        }
    }

    fn reveal(&mut self, value: &mut Value) {
        let (hidden, held) = (&self.hidden, &mut self.held);
        walk(value, &mut Vec::new(), &mut |path, text| {
            // Text streamed in pieces may split a placeholder.
            let streamed = matches!(path.last(), Some(Step::Key(key)) if TEXT_FIELDS.contains(&key.as_str()));
            if !streamed {
                if let Some(revealed) = hidden.reveal_text(text) {
                    *text = revealed;
                }
                return;
            }
            let mut raw = held.remove(path).unwrap_or_default();
            raw.push_str(text);
            let cut = hidden.cut(&raw);
            if cut < raw.len() {
                held.insert(path.to_vec(), raw.split_off(cut));
            }
            *text = hidden.reveal_text(&raw).unwrap_or(raw);
        });
        // A choice that finishes gets the rest of its text.
        let finished: Vec<u64> = value["choices"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|choice| !choice["finish_reason"].is_null())
            .filter_map(|choice| choice["index"].as_u64())
            .collect();
        for index in finished {
            for (path, rest) in self.held.extract_if(|path, _| path.get(1) == Some(&Step::Index(index))) {
                append(value, &path, &rest);
            }
        }
    }
}

impl<T: Serialize + DeserializeOwned> Revealed<T> {
    /// A last chunk with the text still held, for a stream that ends without finishing.
    fn rest(&mut self) -> Option<T> {
        if self.held.is_empty() {
            return None;
        }
        let mut value = self.last.take()?;
        value["choices"] = json!([]);
        if let Some(fields) = value.as_object_mut() {
            fields.remove("usage");
        }
        for (path, text) in self.held.drain() {
            append(&mut value, &path, &text);
        }
        serde_json::from_value(value).ok()
    }
}

impl<T: Serialize + DeserializeOwned + Unpin> Stream for Revealed<T> {
    type Item = Result<T, slopfarm_upstream::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        Poll::Ready(match ready!(this.chunks.as_mut().poll_next(cx)) {
            Some(Ok(chunk)) => {
                let Ok(mut value) = serde_json::to_value(&chunk) else {
                    return Poll::Ready(Some(Ok(chunk)));
                };
                this.reveal(&mut value);
                let revealed = T::deserialize(&value).unwrap_or(chunk);
                this.last = Some(value);
                Some(Ok(revealed))
            }
            Some(Err(error)) => {
                this.done = true;
                Some(Err(error))
            }
            None => {
                this.done = true;
                this.rest().map(Ok)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk;
    use futures_util::StreamExt;
    use slopfarm_types::ChatCompletionChunk;

    /// Characters of `alphabet` that look random, the same for the same seed.
    fn fill(alphabet: &[u8], len: usize, seed: u64) -> String {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                char::from(alphabet[(state % alphabet.len() as u64) as usize])
            })
            .collect()
    }

    fn guid(seed: u64) -> String {
        [8, 4, 4, 4, 12]
            .iter()
            .enumerate()
            .map(|(i, &n)| fill(HEX, n, seed * 10 + i as u64))
            .collect::<Vec<_>>()
            .join("-")
    }

    /// Secrets of each kind, built from pieces so that no scanner takes them for real
    /// ones, with the part each placeholder keeps.
    fn samples() -> Vec<(&'static str, String, &'static str)> {
        let p = |a: &str, b: &str| format!("{a}{b}");
        vec![
            (
                "anthropic",
                p("sk-ant-", "api03-") + &fill(B64URL, 93, 1) + "AA",
                "sk-ant-api03-",
            ),
            (
                "openai",
                p("sk-pr", "oj-") + &fill(B62, 20, 2) + &p("T3Blbk", "FJ") + &fill(B62, 20, 3),
                "sk-proj-",
            ),
            ("openrouter", p("sk-or-", "v1-") + &fill(HEX, 64, 4), "sk-or-v1-"),
            ("deepseek", p("sk", "-") + &fill(HEX, 32, 5), "sk-"),
            ("aws_access_key", p("AK", "IA") + &fill(UPPER, 16, 6), "AKIA"),
            (
                "aws_secret_key",
                p("aws_secret_access_key = ", &fill(B64, 40, 7)),
                "aws_secret_access_key = ",
            ),
            ("github", p("gh", "p_") + &fill(B62, 36, 8), "ghp_"),
            (
                "github_fine_grained",
                p("github_", "pat_") + &fill(B62, 22, 9) + "_" + &fill(B62, 59, 10),
                "github_pat_",
            ),
            ("gitlab", p("gl", "pat-") + &fill(B62, 20, 11), "glpat-"),
            (
                "slack",
                p("xo", "xb-") + "1234567890-1234567890-" + &fill(B62, 24, 12),
                "xoxb-",
            ),
            ("stripe", p("sk_", "live_") + &fill(B62, 24, 13), "sk_live_"),
            (
                "slack-user-token",
                p("xo", "xe-") + "1234567890-1234567890-1234567890-" + &fill(B62, 30, 141),
                "xoxe-",
            ),
            (
                "facebook-page-access-token",
                p("EA", "AM") + &fill(B62, 100, 142),
                "EAAM",
            ),
            (
                "dropbox-long-lived-api-token",
                p("dropbox", "_token = ") + &fill(B62, 11, 143) + "AAAAAAAAAA" + &fill(B62, 43, 144),
                "dropbox_token = ",
            ),
            (
                "authress-service-client-access-key",
                p("sc", "_")
                    + &fill(B62, 12, 145)
                    + "."
                    + &fill(B62, 5, 146)
                    + ".acc_"
                    + &fill(B62, 16, 147)
                    + "."
                    + &fill(B64, 40, 148),
                "sc_",
            ),
            (
                "mailchimp-api-key",
                p("mailchimp", "_key = ") + &fill(HEX, 32, 149) + "-us21",
                "mailchimp_key = ",
            ),
            (
                "sentry-org-token",
                p("sntrys_", "eyJpYXQiO")
                    + &fill(B62, 20, 150)
                    + "LCJyZWdpb25fdXJs"
                    + &fill(B62, 20, 151)
                    + "_"
                    + &fill(B62, 43, 152),
                "sntrys_eyJpYXQiO",
            ),
            ("google_api_key", p("AI", "za") + &fill(B64URL, 35, 14), "AIza"),
            ("google_oauth_code", p("4/", "0A") + &fill(B64URL, 70, 160), "4/0A"),
            ("google_access_token", p("ya", "29.") + &fill(B64URL, 150, 161), "ya29."),
            ("google_refresh_token", p("1//", "0") + &fill(B64URL, 100, 162), "1//0"),
            ("huggingface", p("h", "f_") + &fill(LETTERS, 34, 15), "hf_"),
            ("groq", p("gs", "k_") + &fill(B62, 52, 16), "gsk_"),
            (
                "jwt",
                p("eyJhbGciOiJIUzI1NiJ9.", "eyJzdWIiOiIxMjM0NTY3ODkwIn0.") + &fill(B64URL, 43, 17),
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.",
            ),
            (
                "private_key",
                p("-----BEGIN RSA PRIVATE ", "KEY-----\n")
                    + &fill(B64, 64, 18)
                    + "\n"
                    + &fill(B64, 40, 19)
                    + "\n-----END RSA PRIVATE KEY-----",
                "-----BEGIN RSA PRIVATE KEY-----\n",
            ),
            (
                "url_password",
                p("postgres://admin:", "s3cretPassw0rd@db.example.com/app"),
                "postgres://admin:",
            ),
            (
                "url_code",
                p("https://example.com/callback?co", "de=") + &fill(HEX, 20, 163),
                "https://example.com/callback?code=",
            ),
            ("env", p("DATABASE_PASS", "WORD=hunter2hunter2"), "DATABASE_PASSWORD="),
            (
                "bearer",
                p("Authorization: Bear", "er ") + &fill(B62, 32, 20),
                "Authorization: Bearer ",
            ),
            (
                "authorization",
                p("Authorization: Bas", "ic ") + &fill(B64, 24, 21),
                "Authorization: Basic ",
            ),
            (
                "assignment",
                p("\"client_secret\": ", "\"") + &fill(B62, 24, 22) + "\"",
                "\"client_secret\": \"",
            ),
            (
                "netrc",
                p("machine github.com login me pass", "word ") + &fill(B62, 20, 23),
                "machine github.com login me password ",
            ),
            (
                "curl_user",
                p("curl -u admin:", &fill(B62, 16, 24)) + " https://example.com",
                "curl -u admin:",
            ),
            ("setting", p("pass", "word: ") + &fill(B62, 20, 90), "password: "),
            (
                "password_flag",
                p("mysql -u root -", "p") + &fill(B62, 16, 91),
                "mysql -u root -p",
            ),
            ("fireworks", p("fw", "_") + &fill(B62, 24, 25), "fw_"),
            ("tavily", p("tvly-", "dev-") + &fill(B62, 32, 26), "tvly-dev-"),
            (
                "langsmith",
                p("lsv2_", "pt_") + &fill(HEX, 32, 27) + "_" + &fill(HEX, 10, 28),
                "lsv2_pt_",
            ),
            ("databricks-api-token", p("da", "pi") + &fill(HEX, 32, 29), "dapi"),
            ("vault-service-token", p("hv", "s.") + &fill(B64URL, 95, 30), "hvs."),
            (
                "grafana-service-account-token",
                p("gl", "sa_") + &fill(B62, 32, 31) + "_" + &fill(HEX, 8, 32),
                "glsa_",
            ),
            (
                "postman-api-token",
                p("PM", "AK-") + &fill(HEX, 24, 33) + "-" + &fill(HEX, 34, 34),
                "PMAK-",
            ),
            (
                "twitter-bearer-token",
                p("twitter_", "bearer = ") + &"A".repeat(22) + &fill(B62, 90, 35),
                "twitter_bearer = AAAAAAAAAAAAAAAAAAAAAA",
            ),
            (
                "telegram-bot-api-token",
                p("telegram_", "token: 1234567:A") + &fill(B62, 34, 36),
                "telegram_token: 1234567:A",
            ),
            (
                "age-secret-key",
                p("AGE-SECRET-", "KEY-1") + &fill(b"QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L", 58, 35),
                "AGE-SECRET-KEY-1",
            ),
            ("sourcegraph-access-token", p("sg", "p_") + &fill(HEX, 40, 36), "sgp_"),
            (
                "adafruit-api-key",
                p(
                    "adafruit_key = ",
                    &fill(b"abcdefghijklmnopqrstuvwxyz0123456789", 32, 37),
                ),
                "adafruit_key = ",
            ),
            (
                "microsoft-teams-webhook",
                p("https://acme.webhook.office.com/", "webhookb2/")
                    + &guid(38)
                    + "@"
                    + &guid(39)
                    + "/IncomingWebhook/"
                    + &fill(HEX, 32, 40)
                    + "/"
                    + &guid(41),
                "https://acme.webhook.office.com/webhookb2/",
            ),
            (
                "azure_sas",
                p("https://acme.blob.core.windows.net/c/b?sv=2022-11-02&s", "ig=") + &fill(B64, 43, 93) + "%3D",
                "https://acme.blob.core.windows.net/c/b?sv=2022-11-02&sig=",
            ),
            // Keys of providers that no kind names, such as the owner's examples and
            // slopfarm's own.
            (
                "prefixed_key",
                p("dfsa_", "sk_") + "747mq384908krdxqx293rr8frenvrt98rxm",
                "dfsa_sk_",
            ),
            (
                "prefixed_key",
                p("ow", "m_") + "9ddjgs3fse747mq384908krdxqx293rr8frenvrt98rxm",
                "owm_",
            ),
            ("prefixed_key", p("s", "f-") + &fill(HEX, 48, 42), "sf-"),
            // A temporary key is still a key: only a name that starts with `tmp` is none.
            ("prefixed_key", p("sk_t", "mp_") + &fill(B62, 32, 121), "sk_tmp_"),
        ]
    }

    /// The kinds that find secrets in a text, in order.
    fn kinds(secrets: &Secrets, text: &str) -> Vec<String> {
        let parts = secrets.parts(text, &Known::default());
        parts
            .into_iter()
            .filter_map(|(_, kind, _)| Some(kind?.name.clone()))
            .collect()
    }

    async fn secrets() -> Secrets {
        let store = Store::open(&crate::temp_dir().join("journal.db")).await.unwrap();
        Secrets::load(store).await.unwrap()
    }

    #[tokio::test]
    async fn every_placeholder_fits_the_pattern_of_its_kind() {
        let secrets = secrets().await;
        for (kind, secret, _) in samples() {
            let mut value = json!(format!("{secret}\n"));
            secrets.hide_value(&mut value, &mut Hidden::default());
            let placeholder = value.as_str().unwrap().to_owned();
            let pattern = &secrets.kinds.iter().find(|k| k.name == kind).unwrap().pattern;
            assert!(
                pattern.is_match(placeholder.as_bytes()),
                "{kind}: {secret} became {placeholder}"
            );
        }
    }

    #[tokio::test]
    async fn a_placeholder_keeps_the_alphabet_of_its_secret() {
        let secrets = secrets().await;
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"key");
        let shaped = secrets.kinds.iter().find(|k| matches!(k.spelling, Shape)).unwrap();
        for alphabet in ALPHABETS {
            let secret: String = alphabet.iter().cycle().take(64).map(|&b| char::from(b)).collect();
            let placeholder = derive(&key, shaped, &secret);
            assert!(
                placeholder.bytes().all(|b| alphabet.contains(&b)),
                "{secret} became {placeholder}"
            );
        }
    }

    #[tokio::test]
    async fn a_placeholder_keeps_only_unicode_escapes() {
        let secrets = secrets().await;
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"key");
        let shaped = secrets.kinds.iter().find(|k| matches!(k.spelling, Shape)).unwrap();
        let placeholder = derive(&key, shaped, r"Gr\u00fcn\Passw0rd\Secret");
        assert!(placeholder.contains(r"\u00fc"), "{placeholder}");
        assert!(
            !placeholder.contains(r"\P") && !placeholder.contains(r"\S"),
            "{placeholder}"
        );
    }

    #[tokio::test]
    async fn every_kind_keeps_its_identifying_part_and_shape() {
        let secrets = secrets().await;
        for (kind, secret, kept) in samples() {
            let text = format!("{secret}\n");
            let found = kinds(&secrets, &text);
            assert!(found.iter().all(|k| k == kind), "{kind} found as {found:?}");
            let mut hidden = Hidden::default();
            let mut value = json!(text);
            let known = || secrets.known.read().unwrap().len();
            let before = known();
            assert!(secrets.hide_value(&mut value, &mut hidden), "{kind} found");
            assert_eq!(known(), before + 1, "{kind} is one secret, with one placeholder");
            let replaced = value.as_str().unwrap().to_owned();
            let placeholder = &replaced[..replaced.len() - 1];
            assert_ne!(placeholder, secret, "{kind}");
            assert!(placeholder.starts_with(kept), "{kind} keeps {kept:?}: {placeholder}");
            assert_eq!(placeholder.chars().count(), secret.chars().count(), "{kind}");
            let hex = |text: &str| text.bytes().filter(u8::is_ascii_hexdigit).count();
            if kind == "grafana-service-account-token" {
                assert_eq!(
                    hex(&placeholder[placeholder.len() - 8..]),
                    8,
                    "a hex part stays hex: {placeholder}"
                );
            }
            assert_eq!(hidden.reveal_text(&replaced).as_deref(), Some(text.as_str()), "{kind}");

            let mut again = json!(text);
            secrets.hide_value(&mut again, &mut Hidden::default());
            assert_eq!(again, json!(replaced), "{kind} always gets the same placeholder");
        }
    }

    /// One pass finds the keywords of all kinds in any case, also one inside another, such
    /// as `dapi` in `rapidapi`: a kind looks at a text as if each keyword were searched.
    #[tokio::test]
    async fn the_keywords_of_all_kinds_are_found_at_once() {
        let secrets = secrets().await;
        let catalog: Catalog = toml::from_str(CATALOG).unwrap();
        let words = |spec: &KindSpec| spec.keywords.iter().map(|k| k.to_ascii_lowercase()).collect::<Vec<_>>();
        for word in catalog.kind.iter().flat_map(words) {
            let text = format!("a {} b", word.to_ascii_uppercase());
            let (seen, lower) = (secrets.keywords(&text), text.to_ascii_lowercase());
            for (kind, spec) in secrets.kinds.iter().zip(&catalog.kind) {
                let searched = spec.keywords.is_empty() || words(spec).iter().any(|k| lower.contains(k.as_str()));
                assert_eq!(kind.looks_at(&seen), searched, "{} in {text}", kind.name);
            }
        }
    }

    #[tokio::test]
    async fn keywords_skip_only_kinds_that_find_nothing() {
        let secrets = secrets().await;
        let secrets_alone = samples().into_iter().map(|(_, secret, _)| secret);
        let all = secrets_alone.clone().collect::<Vec<_>>().join("\n");
        let arguments = serde_json::to_string(&json!({"content": all})).unwrap();
        for text in secrets_alone.chain([all, arguments]) {
            let seen = secrets.keywords(&text);
            for kind in &secrets.kinds {
                assert!(
                    kind.looks_at(&seen) || !kind.pattern.is_match(&Unescaped::new(&text).bytes),
                    "{} finds a secret without its keywords in {text}",
                    kind.name
                );
            }
        }
    }

    #[tokio::test]
    async fn files_that_tool_calls_write_read_as_files() {
        let secrets = secrets().await;
        let p = |a: &str, b: &str| format!("{a}{b}");
        let env = format!(
            "{}hunter2hunter2\n{}\"{}\"\n{}\n\t{}\n",
            p("DB_PASS", "WORD="),
            p("export API_TO", "KEN="),
            fill(B62, 24, 43),
            p("gh", "p_") + &fill(B62, 36, 8),
            p("AK", "IA") + &fill(UPPER, 16, 6),
        );
        let settings = format!("{{\n  \"client_{}\": \"{}\"\n}}\n", "secret", fill(B62, 24, 44));
        assert_eq!(kinds(&secrets, &env), ["env", "env", "github", "aws_access_key"]);
        assert_eq!(kinds(&secrets, &settings), ["assignment"]);
        for file in [env, settings] {
            let written = serde_json::to_string(&json!({"path": "f", "content": file})).unwrap();
            assert_eq!(kinds(&secrets, &written), kinds(&secrets, &file), "{written}");
            let mut hidden = Hidden::default();
            let mut sent = json!(written);
            secrets.hide_value(&mut sent, &mut hidden);
            let sent = sent.as_str().unwrap();
            assert!(serde_json::from_str::<Value>(sent).is_ok(), "{sent}");
            assert_eq!(hidden.reveal_text(sent), Some(written));
        }
        for command in [
            p("export DB_PASS", "WORD=hunter3hunter3 && ./run.sh"),
            p("PGPASS", "WORD=Tr0ub4dorXyz psql -h db"),
            p("Run it with API_TO", "KEN=Zx9Qw7Er5Ty3 ./run.sh"),
        ] {
            let arguments = json!({"command": command}).to_string();
            assert_eq!(kinds(&secrets, &command), ["env"], "{command}");
            assert_eq!(kinds(&secrets, &arguments), ["env"], "{arguments}");
        }
        let read = Unescaped::new(r#"a\nb\\nc\"d"#);
        assert_eq!(read.bytes, b"a\nb\\nc\"d", "an escaped backslash escapes no n");
        assert_eq!(read.in_text(6..8), 8..11, "a range takes the escapes in it");
    }

    #[tokio::test]
    async fn specific_kinds_win_and_placeholders_stay() {
        let secrets = secrets().await;
        let (_, key, _) = samples().into_iter().find(|(kind, ..)| *kind == "openai").unwrap();
        let mut hidden = Hidden::default();
        let mut env = json!(format!("OPENAI_API_KEY={key}\n"));
        secrets.hide_value(&mut env, &mut hidden);
        let env = env.as_str().unwrap().to_owned();
        assert!(env.starts_with("OPENAI_API_KEY=sk-proj-"), "{env}");
        assert!(env.contains("T3BlbkFJ"), "the marker of OpenAI keys stays: {env}");

        let mut again = json!(env);
        let mut second = Hidden::default();
        assert!(
            !secrets.hide_value(&mut again, &mut second),
            "a placeholder stays as it is"
        );
        assert_eq!(
            second.reveal_text(&env),
            Some(format!("OPENAI_API_KEY={key}\n")),
            "a placeholder that came back"
        );
    }

    #[tokio::test]
    async fn every_kind_streamed_a_character_at_a_time_is_revealed() {
        let secrets = secrets().await;
        let text = samples()
            .into_iter()
            .map(|(_, secret, _)| secret)
            .collect::<Vec<_>>()
            .join("\n");
        let arguments = serde_json::to_string(&json!({"token": text})).unwrap();
        let mut hidden = Hidden::default();
        let mut sent = json!([text, arguments]);
        secrets.hide_value(&mut sent, &mut hidden);
        let (sent_text, sent_arguments) = (sent[0].as_str().unwrap(), sent[1].as_str().unwrap());
        assert!(
            serde_json::from_str::<Value>(sent_arguments).is_ok(),
            "escapes in JSON text stay escapes: {sent_arguments}"
        );

        // Each streamed field with a delta that holds one piece of it.
        type Delta = fn(&str) -> Value;
        let fields: [(&str, Delta); 5] = [
            ("/content", |c| json!({"content": c})),
            (
                "/tool_calls/0/function/arguments",
                |c| json!({"tool_calls": [{"index": 0, "function": {"arguments": c}}]}),
            ),
            (
                "/tool_calls/0/custom/input",
                |c| json!({"tool_calls": [{"index": 1, "type": "custom", "custom": {"input": c}}]}),
            ),
            (
                "/reasoning_details/0/summary",
                |c| json!({"reasoning_details": [{"index": 0, "type": "reasoning.summary", "summary": c}]}),
            ),
            ("/audio/transcript", |c| json!({"audio": {"transcript": c}})),
        ];
        for (field, delta) in fields {
            let (sent, expected) = if field.ends_with("arguments") {
                (sent_arguments, &arguments)
            } else {
                (sent_text, &text)
            };
            let pieces = sent
                .chars()
                .map(|c| json!({"index": 0, "delta": delta(&c.to_string())}));
            let finish = json!({"index": 0, "delta": {}, "finish_reason": "stop"});
            let out = revealed(pieces.chain([finish]).map(chunk).collect(), &hidden).await;
            assert_eq!(
                &joined(&out, |d| d.pointer(field).and_then(Value::as_str).map(str::to_owned)),
                expected,
                "{field}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn placeholders_are_remembered_for_stored_completions() {
        let secrets = secrets().await;
        let text = samples()
            .into_iter()
            .map(|(_, secret, _)| secret)
            .collect::<Vec<_>>()
            .join("\n");
        let mut value = json!(text);
        secrets.hide_value(&mut value, &mut Hidden::default());
        let stored = Bytes::from(serde_json::to_vec(&json!({"choices": [{"message": {"content": value}}]})).unwrap());
        // The database learns of new placeholders in the background.
        let made = secrets.known.read().unwrap().len();
        let mut remembered = 0;
        for _ in 0..500 {
            remembered = secrets.store.hidden_secrets().await.unwrap().len();
            if remembered == made {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(remembered, made, "every placeholder, however many arrive at once");
        let reloaded = Secrets::load(secrets.store.clone()).await.unwrap();
        let revealed: Value = serde_json::from_slice(&reloaded.reveal_body(stored)).unwrap();
        assert_eq!(revealed["choices"][0]["message"]["content"], text);
        let mut prose = json!("log in with hunter2hunter2");
        assert!(
            reloaded.hide_value(&mut prose, &mut Hidden::default()),
            "a secret of an earlier request is hidden anywhere"
        );
    }

    #[tokio::test]
    async fn ordinary_text_stays() {
        let secrets = secrets().await;
        let made = [
            format!("\"integrity\": \"sha512-{}==\"", fill(B64, 86, 50)),
            format!("\"narHash\": \"sha256-{}=\"", fill(B64, 43, 51)),
            format!("an opaque blob ab_{}", fill(B62, 297, 52)),
            // Ids after `id`, names with numbers or UUIDs, and names of paths, files and
            // hosts with hashes, all seen live.
            format!(
                "<task-id>b5t1l90d1</task-id>\n<tool-use-id>call_{}</tool-use-id>",
                fill(HEX, 32, 94)
            ),
            format!("{{\"type\": \"tool_use\", \"id\": \"toolu_{}\"}}", fill(B62, 24, 95)),
            format!("HTTP 429, request id req_{}, model sent", fill(B62, 24, 96)),
            format!("\"sessionId\": \"ses_{}\",", fill(B62, 26, 97)),
            format!(
                "200  base  {{\"id\":\"gw-{}-{}\"}}",
                fill(HEX, 12, 98),
                fill(HEX, 7, 99)
            ),
            format!("WebSearch\nmcp__{}__search_docs\nmcp__{}__fetch", guid(51), guid(52)),
            format!(
                "-rwxr-xr-x 1 root root 474 Dec 10 01:55 nixos-{}.conf",
                fill(HEX, 64, 100)
            ),
            format!("systemd-private-{}-chronyd.service-dsfOlE", fill(HEX, 32, 101)),
            format!("(transcript_frr_config-{}.wasm)", fill(HEX, 16, 102)),
            format!("api-{}.example.com", fill(HEX, 24, 103)),
            format!("Running target/debug/deps/transcript_frr_config-{}", fill(HEX, 16, 104)),
            format!("src/app/.git/objects/pack/pack-{}.pack", fill(HEX, 40, 105)),
            format!("ControlSocket /tmp/ssh_control_{} already exists", fill(HEX, 40, 106)),
            format!("/tmp/rn_image_picker_lib_temp_{}.png", guid(53)),
            format!(
                "![avatar](https://img.example.com/?url=avatar.png&sig={})",
                fill(HEX, 64, 107)
            ),
            // MCP tool names with ids of any shape, hashes named by their algorithm,
            // temporary names, files with extensions in capitals or with digits, and paths
            // of Windows, also in JSON text.
            format!(
                "mcp__{}__search\nmcp__{}__search",
                fill(HEX, 32, 108),
                fill(HEX, 12, 109)
            ),
            format!(
                "Call mcp__{}__list_items with a query.",
                fill(b"0123456789ABCDEFGHJKMNPQRSTVWXYZ", 26, 110)
            ),
            format!(
                "mcp__srv_{}__search and mcp__my-server-{}__get_issue",
                fill(B62, 16, 111),
                fill(HEX, 12, 112)
            ),
            format!("{{\"tool\": \"mcp__{}__search\"}}", fill(B62, 22, 113)),
            format!("the blob sha256-{} is missing", fill(HEX, 64, 114)),
            format!(
                "wrote tmp_{} and temp-{} to disk",
                fill(B62, 24, 119),
                fill(B62, 24, 120)
            ),
            format!("photo-{}.JPG, archive-{}.7z", fill(HEX, 32, 115), fill(HEX, 40, 116)),
            format!(
                "C:\\Users\\me\\AppData\\Local\\pip-build-{}\\setup.py",
                fill(B62, 24, 117)
            ),
            format!("{{\"path\": \"C:\\\\Temp\\\\tmp-{}\\\\file.txt\"}}", fill(B62, 24, 118)),
            // OpenCode's ids of sessions, messages and parts.
            format!(
                "opencode run --session ses_{}{} again",
                fill(HEX, 12, 121),
                fill(B62, 14, 122)
            ),
            format!(
                "part prt_{}{} of msg_{}{}",
                fill(HEX, 12, 123),
                fill(B62, 14, 124),
                fill(HEX, 12, 125),
                fill(B62, 14, 126)
            ),
            // Classes of fonts, ids of Vercel, also in JSON in JSON, and a hash that
            // versions a script, all seen live.
            format!("<html class=\"geist_{}-module__T19VSG__variable\">", fill(HEX, 8, 130)),
            format!("DEPLOYMENT_NOT_FOUND\nfra1::crxqz-1765400000000-{}", fill(HEX, 12, 131)),
            format!(
                "{{\"a\": \"{{\\\"html\\\": \\\"<html data-dpl-id=\\\\\\\"dpl_{}\\\\\\\">\\\"}}\"}}",
                fill(B62, 28, 132)
            ),
            format!(
                "<script src=\"/static/editorial.js?v=h-{}\"></script>",
                fill(HEX, 64, 133)
            ),
        ];
        let hidden = [
            "MAX_TOKENS=100000000",
            "the bearer of the news",
            "see https://example.com:8080/path",
            "sk-learn is a library",
            "ghp_short",
            "commit 3f786850e387550fdab836ed7e6dc881de23001b fixed it",
            "sourcegraph indexed commit 3f786850e387550fdab836ed7e6dc881de23001b",
            "API_KEY=${API_KEY}\nDB_PASSWORD=$DB_PASSWORD",
            "{\"password\": \"{{ .Values.password }}\", \"api_key\": \"process.env.API_KEY\"}",
            "post-ResolveCanonicalModel and nil-ResponsesToolMessage",
            "agent_rest_tasks_taskId_pushNotificationConfigs_configId_delete",
            "see #what-is---chatcompletionsadapter",
            "target/debug/deps/slopfarm_core-1a2b3c4d5e6f7a8b",
            "request 123e4567-e89b-42d3-a456-426614174000",
            "anthropic-beta: interleaved-thinking-2025-05-14",
            "def test_authentication_v2_handler():",
            "my-component-implementation2-details",
            "user-550e8400-e29b-41d4-a716-446655440000",
            "backup-20261207-1234567890",
            "see docs/how-to-use-hooks-in-2024-guide",
            "password: getPassword()",
            "  apiKey: process.env.API_KEY",
            "password: hashedPassword",
            "  api_key: Option<String>,",
            "api_key: Optional[str] = None",
            "password = self.password_input.text()",
            "password: *default_password",
            "secretName: my-tls-secret",
            "mkdir -p some/dir/path",
            "docker run -p 8080:8080 nginx",
            "mysql -u root -p app",
            "docker login --password-stdin",
            "gh auth login --token $GITHUB_TOKEN",
            "\"anthropic-beta\": \"mid-conversation-model-switch-2026-03-04\"",
            "async fn sync_restarts_after_every_failed_fetch_within_10000_ms_again() {",
            "  api_key: os.environ/SLOPFARM_KEY",
            "/tmp/tool-results/mcp-Claude_Browser-shot-1765400000000-x7k2p9.jpg",
            "cannot remove `incremental/default_free_core-2ac0bl1rjcbfc/s-hcx8rqb0fe-1y2v3k5-working`",
            // Code, placeholders and templates, all seen live.
            "API_KEY_FILE = os.path.expanduser(\"~/.config/key\")",
            "TOKEN_FILE = os.path.join(SECRETS_DIR, \"token\")",
            "API_KEY=sk-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            "export OPENAI_API_KEY=sk-proj-1234xxxxxxxxxxxxxxxxxxxx",
            "use codeva-placeholder2bcdefghijklmnop for now",
            "{\"api_key\": \"your-api-key-here\"}",
            "f\"postgres://{user}:{password}@{host}/db\"",
            // Parameters named `code` that hold no secret.
            "https://example.com/search?code=python&lang=en",
            "https://example.com/?code=my-readable-promo-code",
            "https://example.com/?code=1234567890123456",
            "https://github.com/search?q=hiding&type=code",
            // Names and words where a password could be.
            "{\"password\": \"new_password\"}",
            "password_field: \"user_password\"\npassword = \"password1\"\npassword = \"password\"\n",
            "\"api_key\": \"OPENAI_API_KEY\"",
            "DB_PASSWORD=postgres_password\nSECRET_KEY=change-me-in-production\n",
            "app --password new_password",
            "VAULT_TOKEN_PATH=secrets/scalr/42/gitlab-runner",
            // Hexdumps.
            "00000000: 7f45 4c46 0201 0100 0000 0000 0000 0000  .ELF............\n",
            "00000010  03 00 3e 00 01 00 00 00  40 10 00 00 00 00 00 00  |..>.....@.......|\n",
            "7f454c4602010100000000000000000003003e00010000004010000000000000\n",
        ]
        .map(str::to_owned)
        .into_iter()
        .chain(made)
        .filter(|text| secrets.hide_value(&mut json!(text), &mut Hidden::default()))
        .collect::<Vec<_>>();
        assert!(hidden.is_empty(), "{hidden:#?}");
    }

    /// A sign-in that redirects with a code, such as Google's, keeps every parameter but
    /// the code.
    #[tokio::test]
    async fn oauth_codes_in_urls_are_hidden_and_the_rest_stays() {
        let secrets = secrets().await;
        let google = format!(
            "http://localhost:1/?state={}&iss=https://accounts.google.com&code=4/0A{}&scope=\
             https://www.googleapis.com/auth/gmail.readonly%20https://www.googleapis.com/auth/drive",
            fill(B62, 30, 164),
            fill(B64URL, 70, 165)
        );
        let encoded = format!("callback?code=4%2F0A{}&state=abc", fill(B64URL, 70, 166));
        let github = format!("https://example.com/callback?code={}&state=xyz", fill(HEX, 20, 167));
        for (url, kind, before) in [
            (google, "google_oauth_code", "code=4/0A"),
            (encoded, "google_oauth_code", "code=4%2F0A"),
            (github, "url_code", "code="),
        ] {
            assert_eq!(kinds(&secrets, &url), [kind], "{url}");
            let mut value = json!(url);
            secrets.hide_value(&mut value, &mut Hidden::default());
            let hidden = value.as_str().unwrap();
            let start = url.find(before).unwrap() + before.len();
            let end = start + url[start..].find('&').unwrap();
            assert_eq!(
                (&hidden[..start], &hidden[end..]),
                (&url[..start], &url[end..]),
                "{hidden}"
            );
            assert_ne!(hidden[start..end], url[start..end], "{hidden}");
        }
    }

    #[tokio::test]
    async fn a_key_whose_random_part_has_dashes_is_found() {
        let secrets = secrets().await;
        let missed: Vec<_> = (0..1000)
            .map(|seed| format!("xk-{}", fill(B64URL, [32, 43, 48, 64][seed % 4], seed as u64)))
            .filter(|key| {
                let mut value = json!(format!("use {key} here"));
                secrets.hide_value(&mut value, &mut Hidden::default());
                value.as_str().unwrap().contains(&key[key.len() - 16..])
            })
            .collect();
        assert!(missed.len() <= 1, "{} of 1000 missed: {missed:?}", missed.len());
    }

    #[tokio::test]
    async fn unquoted_settings_headers_and_flags_are_found() {
        let secrets = secrets().await;
        let (password, key) = ("S3cr3tPassw0rd", fill(HEX, 32, 92));
        for (text, secret) in [
            (format!("pass{}: {password}\n", "word"), password),
            (format!("db:\n  host: db\n  pass{}: {password}\n", "word"), password),
            (format!("OPENAI_API_{}: {key}\n", "KEY"), &key),
            (format!("curl -H \"X-API-{}: {key}\" https://example.com", "Key"), &key),
            (format!("curl -H 'api-{}: {key}' https://example.com", "key"), &key),
            (format!("mysql -u root -p{password} app"), password),
            (
                format!("docker login -u me -p {password} registry.example.com"),
                password,
            ),
            (format!("psql \"host=db user=app pass{}={password}\"", "word"), password),
            (format!("gh auth login --to{}={key}", "ken"), &key),
            (format!("export API_{}={key};make", "KEY"), &key),
        ] {
            let parts = secrets.parts(&text, &Known::default());
            let found: Vec<_> = parts.iter().map(|(range, ..)| &text[range.clone()]).collect();
            assert_eq!(found, [secret], "{text}");
        }
    }

    #[tokio::test]
    async fn a_key_gets_the_same_placeholder_in_every_context() {
        let secrets = secrets().await;
        let key = format!("{}{}", "ow", "m_9ddjgs3fse747mq384908krdxqx293rr8frenvrt98rxm");
        let other = format!("{}{}", "ow", "m_8ddjgs3fse747mq384908krdxqx293rr8frenvrt98rxm");
        let mut hidden = Hidden::default();
        let mut prose = json!(format!("use {key} here"));
        secrets.hide_value(&mut prose, &mut hidden);
        let placeholder = prose.as_str().unwrap()[4..4 + key.len()].to_owned();
        assert!(placeholder.starts_with("owm_") && placeholder != key, "{placeholder}");
        for text in [
            format!("OWM_API_KEY={key}\n"),
            format!("curl 'https://api.openweathermap.org/data/2.5/weather?q=Berlin&appid={key}&units=metric'"),
            format!("Authorization: Bearer {key}"),
            format!("It sends Authorization: Bearer {key}."),
            format!("export OWM_API_KEY={key}; make"),
            format!("{key} {other}"),
            format!("{{\"id\": \"weather\", \"apiKey\": \"{key}\"}}"),
            serde_json::to_string(&json!({"path": ".env", "content": format!("A=1\nOWM_API_KEY={key}\n")})).unwrap(),
        ] {
            let mut value = json!(text);
            secrets.hide_value(&mut value, &mut hidden);
            let sent = value.as_str().unwrap();
            assert!(sent.contains(&placeholder), "{sent}");
            assert!(!sent.contains(&key) && !sent.contains(&other), "{sent}");
            assert_eq!(hidden.reveal_text(sent), Some(text));
        }
    }

    #[tokio::test]
    async fn a_secret_with_line_breaks_has_one_placeholder_in_every_spelling() {
        let secrets = secrets().await;
        let pem = format!(
            "-----BEGIN RSA PRIVATE KEY-----\n{}\n{}\n-----END RSA PRIVATE KEY-----",
            fill(B64, 64, 80),
            fill(B64, 40, 81)
        );
        let file = |content: &str| json!({"path": "id_rsa", "content": content}).to_string();
        let mut hidden = Hidden::default();
        let mut prose = json!(format!("my key:\n{pem}\nkeep it"));
        secrets.hide_value(&mut prose, &mut hidden);
        let sent = prose.as_str().unwrap();
        let placeholder = &sent["my key:\n".len()..sent.len() - "\nkeep it".len()];
        assert_ne!(placeholder, pem);
        // The model writes the key to a file: in JSON text, with its line breaks escaped.
        assert_eq!(hidden.reveal_text(&file(placeholder)), Some(file(&pem)));
        // The key in JSON text gets the same placeholder, spelled with escapes.
        let mut arguments = json!(file(&pem));
        let mut again = Hidden::default();
        secrets.hide_value(&mut arguments, &mut again);
        assert_eq!(arguments, json!(file(placeholder)));
        assert_eq!(again.reveal_text(&file(placeholder)), Some(file(&pem)));
    }

    #[tokio::test]
    async fn an_even_key_keeps_its_placeholder_when_it_comes_back() {
        let secrets = secrets().await;
        let text = "API_KEY=ab-aaaaaaaaaa1bbbbbbbbbb111111111\n";
        let mut value = json!(text);
        secrets.hide_value(&mut value, &mut Hidden::default());
        let sent = value.as_str().unwrap().to_owned();
        assert_ne!(sent, text);
        let mut again = json!(sent);
        let mut hidden = Hidden::default();
        assert!(
            !secrets.hide_value(&mut again, &mut hidden),
            "a placeholder stays: {sent}"
        );
        assert_eq!(hidden.reveal_text(&sent).as_deref(), Some(text));
    }

    #[tokio::test]
    async fn a_secret_that_holds_a_key_is_hidden_whole() {
        let secrets = secrets().await;
        let key = format!("pw_{}", fill(B62, 24, 70));
        for text in [
            format!("DB_PASSWORD={key}!Zx9Qw7Er5Ty3\n"),
            format!("DB_PASSWORD=Zx9Qw7Er5Ty3!{key}\n"),
            format!("API_KEY={key}:Zx9Qw7Er5Ty3\n"),
            format!("postgres://admin:{key}!Zx9Qw7Er5Ty3@db.example.com/app"),
            format!("Authorization: Bearer {key}~Zx9Qw7Er5Ty3"),
        ] {
            let mut hidden = Hidden::default();
            let mut value = json!(text);
            secrets.hide_value(&mut value, &mut hidden);
            let sent = value.as_str().unwrap().to_owned();
            assert!(!sent.contains("Zx9Qw7Er5Ty3"), "{sent}");
            assert_eq!(hidden.reveal_text(&sent).as_deref(), Some(text.as_str()));
            let mut again = json!(sent);
            assert!(
                !secrets.hide_value(&mut again, &mut Hidden::default()),
                "a placeholder stays: {sent}"
            );
        }
    }

    #[tokio::test]
    async fn names_and_schemas_stay_but_their_text_is_searched() {
        let secrets = secrets().await;
        let (tool, property) = ("get_HTTPResponseHeadersForUrl", "image_base64EncodedContentV2");
        let dsn = format!("postgres://admin:{}@db/app", "S3cr3tPassw0rd");
        let schema = json!({"type": "object", "properties": {
            property: {"type": "string", "pattern": "^[A-Za-z0-9+/]+$"},
            "dsn": {"type": "string", "format": "uri", "default": dsn},
        }, "required": [property, "dsn"]});
        let mut request = json!({
            "messages": [{"role": "assistant", "tool_calls": [{"type": "function", "function": {"name": tool, "arguments": "{}"}}]}],
            "tools": [{"type": "function", "function": {"name": tool, "parameters": schema}}],
            "tool_choice": {"type": "function", "function": {"name": tool}},
            "response_format": {"type": "json_schema", "json_schema": {"name": "answer", "schema": schema}},
        });
        let before = request.to_string();
        let mut hidden = Hidden::default();
        secrets.hide_value(&mut request, &mut hidden);
        let sent = request.to_string();
        assert!(!sent.contains("S3cr3tPassw0rd"), "{sent}");
        assert_eq!(hidden.reveal_text(&sent), Some(before), "only the secret changed");
    }

    #[tokio::test]
    async fn ids_stay_for_the_provider_to_find() {
        let secrets = secrets().await;
        let call = format!("call_{}", fill(B62, 24, 60));
        let file = format!("file-{}", fill(B62, 24, 61));
        let mut request = json!({"messages": [
            {"role": "assistant", "tool_calls": [{"id": call, "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": call, "content": format!("done, see {call}")},
            {"role": "user", "content": [{"type": "file", "file": {"file_id": file}}]},
        ]});
        let mut hidden = Hidden::default();
        secrets.hide_value(&mut request, &mut hidden);
        let messages = &request["messages"];
        assert_eq!(messages[0]["tool_calls"][0]["id"], call);
        assert_eq!(messages[1]["tool_call_id"], call);
        assert_eq!(messages[2]["content"][0]["file"]["file_id"], file);
        let content = messages[1]["content"].as_str().unwrap();
        assert!(!content.contains(&call), "an id in text looks like a key: {content}");
        assert_eq!(hidden.reveal_text(content), Some(format!("done, see {call}")));
    }

    #[tokio::test]
    async fn placeholders_that_came_back_count_whatever_they_look_like() {
        let secrets = secrets().await;
        // Too even to pass as a secret, as a placeholder may be by chance.
        let placeholder = "aaaaaaaabbbb";
        secrets
            .known
            .write()
            .unwrap()
            .insert(placeholder.into(), "the real one".into());
        let text = format!("password = \"{placeholder}\"");
        let body = Bytes::from(json!({"content": text}).to_string());
        let revealed: Value = serde_json::from_slice(&secrets.reveal_body(body)).unwrap();
        assert_eq!(revealed["content"], "password = \"the real one\"");
        let mut hidden = Hidden::default();
        assert!(!secrets.hide_value(&mut json!(text), &mut hidden));
        assert_eq!(hidden.reveal_text(&text).unwrap(), "password = \"the real one\"");
        // Also where no kind would find it.
        let prose = format!("it is {placeholder} now");
        let mut hidden = Hidden::default();
        assert!(!secrets.hide_value(&mut json!(prose), &mut hidden));
        assert_eq!(hidden.reveal_text(&prose).unwrap(), "it is the real one now");
        // Also where a kind finds only its rest, after a start that looks like a word.
        let placeholder = "sk-proj-X-fBwy50O1TQbfPxCzWyT3BlbkFJdAHCfPixKL4SQ4Vx3fdQ";
        secrets
            .known
            .write()
            .unwrap()
            .insert(placeholder.into(), "the real key".into());
        let env = format!("OPENAI_API_KEY={placeholder}\n");
        let mut hidden = Hidden::default();
        assert!(!secrets.hide_value(&mut json!(env), &mut hidden), "{env}");
        assert_eq!(hidden.reveal_text(&env).unwrap(), "OPENAI_API_KEY=the real key\n");
    }

    #[tokio::test]
    async fn secrets_that_merely_contain_a_keyword_are_hidden() {
        let secrets = secrets().await;
        for text in [
            "DB_PASSWORD=trueN0rth2024",
            "API_TOKEN=myfalse9password1",
            "SECRET_KEY=what3ver-null",
        ] {
            let mut value = json!(text);
            assert!(secrets.hide_value(&mut value, &mut Hidden::default()), "{text}");
        }
    }

    #[tokio::test]
    async fn image_urls_and_data_stay() {
        let secrets = secrets().await;
        let (_, key, _) = samples()
            .into_iter()
            .find(|(kind, ..)| *kind == "aws_access_key")
            .unwrap();
        let mut value = json!({"image_url": {"url": format!("https://bucket.s3.amazonaws.com/a.png?X-Amz-Credential={key}")},
                               "input_audio": {"data": key},
                               "input": [{"type": "input_image", "image_url": format!("data:image/png;base64,{key}")}],
                               "assets": {"chart": {"format": "png", "data_base64": key}}});
        let before = value.clone();
        assert!(!secrets.hide_value(&mut value, &mut Hidden::default()));
        assert_eq!(value, before);
    }

    #[tokio::test]
    async fn text_that_starts_like_a_data_url_is_searched() {
        let secrets = secrets().await;
        let (_, token, _) = samples().into_iter().find(|(kind, ..)| *kind == "github").unwrap();
        for text in [
            format!("data: {{\"token\": \"{token}\"}}\n\ndata: [DONE]\n"),
            format!("data:\n  GITHUB_TOKEN: {token}\n"),
            format!("data:{{\"id\":\"x\",\"token\":\"{token}\"}}"),
        ] {
            let mut value = json!({"role": "tool", "content": text});
            secrets.hide_value(&mut value, &mut Hidden::default());
            assert!(!value.to_string().contains(&token), "{value}");
        }
    }

    #[tokio::test]
    async fn a_secret_found_once_is_hidden_everywhere() {
        let secrets = secrets().await;
        let password = "hunter2hunter2";
        let request = json!({"messages": [
            {"role": "user", "content": format!("log in with {password} please")},
            {"role": "tool", "content": format!("DB_PASS{}={password}\n", "WORD")},
            {"role": "assistant", "content": format!("psql postgres://app:{password}@db/app")},
        ]});
        let mut sent = request.clone();
        let mut hidden = Hidden::default();
        secrets.hide_value(&mut sent, &mut hidden);
        let found = sent["messages"][1]["content"].as_str().unwrap();
        let placeholder = found.trim_end().rsplit('=').next().unwrap().to_owned();
        assert_ne!(placeholder, password);
        assert_eq!(
            sent["messages"][0]["content"],
            format!("log in with {placeholder} please"),
            "in an earlier text, with the same placeholder"
        );
        assert_eq!(
            sent["messages"][2]["content"],
            format!("psql postgres://app:{placeholder}@db/app"),
            "the same placeholder, whatever kind finds it"
        );
        let mut again = request;
        secrets.hide_value(&mut again, &mut Hidden::default());
        assert_eq!(again, sent, "a request is hidden the same way every time");

        // The model repeats the secret, and the next request has it in clear.
        for answer in [
            format!("Your database password is {placeholder}."),
            json!({"command": format!("psql -h db -W {placeholder}")}).to_string(),
        ] {
            let revealed = hidden.reveal_text(&answer).unwrap();
            assert!(revealed.contains(password), "{revealed}");
            let mut next = json!(revealed);
            secrets.hide_value(&mut next, &mut Hidden::default());
            assert_eq!(next, json!(answer));
        }
    }

    /// Short values and words are no secrets, such as the example password of a URL in a
    /// tool result, seen live: hidden wherever it appears, the word `password` changed.
    #[tokio::test]
    async fn short_values_and_words_are_no_secrets() {
        let secrets = secrets().await;
        for text in [
            "postgres://app:dev@db/app",
            "curl -u admin:root https://example.com",
            "machine example.com login me password pass\n",
            "HTTPS_PROXY=http://user:password@proxy:3128",
            "postgres://postgres:Postgres@db/app",
            "curl -u admin:CHANGEME https://example.com",
            "machine example.com login me password sunshine\n",
            "machine example.com login me password Kennwörter\n",
        ] {
            let mut hidden = Hidden::default();
            assert!(!secrets.hide_value(&mut json!(text), &mut hidden), "{text}");
            assert!(hidden.is_empty(), "an answer of ordinary words stays: {text}");
        }
        // Letters in mixed case may be random.
        assert!(secrets.hide_value(&mut json!("postgres://app:xKqPzRmTvB@db/app"), &mut Hidden::default()));
    }

    /// The words that start a secret stay in its placeholder, up to a third of it, such as
    /// `online_` in the name of a file of keys and `Mc_` of passwords, both seen live.
    #[tokio::test]
    async fn the_words_that_start_a_secret_stay() {
        let secrets = secrets().await;
        let account = fill(b"abcdefghijklmnopqrstuvwxyz0123456789", 15, 134);
        let password = format!("Mc_{}Ab1!", fill(B62, 16, 135));
        for (text, kept) in [
            (
                format!("ls ~/.secrets\napi_ohkey_online_{account}\n"),
                "ls ~/.secrets\napi_ohkey_online_",
            ),
            (
                format!("{{\"provider\":\"mailcow\",\"password\":\"{password}\"}}"),
                "{\"provider\":\"mailcow\",\"password\":\"Mc_",
            ),
        ] {
            let mut sent = json!(text);
            assert!(secrets.hide_value(&mut sent, &mut Hidden::default()), "{text}");
            let sent = sent.as_str().unwrap();
            assert!(sent.starts_with(kept) && sent.len() == text.len(), "{sent}");
        }
        // A word with a long number is no name, as in a password seen live.
        let mut sent = json!("{\"password\": \"Qwertzuiopa1725149\"}");
        assert!(secrets.hide_value(&mut sent, &mut Hidden::default()));
        // A key of an alphabet is random from its first character, also where it begins
        // like a word.
        let mut sent = json!(format!(
            "sk-proj-abc-{}T3BlbkFJ{}",
            fill(B64URL, 20, 136),
            fill(B64URL, 20, 137)
        ));
        assert!(secrets.hide_value(&mut sent, &mut Hidden::default()));
        assert!(!sent.as_str().unwrap().starts_with("sk-proj-abc-"), "{sent}");
    }

    /// An old Vault token of letters alone is none, as gitleaks says.
    #[tokio::test]
    async fn a_vault_token_has_a_digit() {
        let secrets = secrets().await;
        for (token, hidden) in [("ABCdefGHIjklMNOpqrSTUvwx", false), ("ABCdefGHIjklMNOpqrSTUvw1", true)] {
            let mut sent = json!(format!("Use s.{token} now"));
            assert_eq!(secrets.hide_value(&mut sent, &mut Hidden::default()), hidden, "{sent}");
        }
    }

    /// A NuGet password ends at its quote, also before more settings on its line.
    #[tokio::test]
    async fn a_nuget_password_ends_at_its_quote() {
        let secrets = secrets().await;
        let rest = r#"<add key="Username" value="someone" />"#;
        let mut sent = json!(format!(r#"<add key="ClearTextPassword" value="Xk9qPz2mWvRt" />{rest}"#));
        assert!(secrets.hide_value(&mut sent, &mut Hidden::default()));
        assert!(sent.as_str().unwrap().ends_with(rest), "{sent}");
    }

    /// What the database remembers that is no secret by the rules of the kind that found
    /// it, such as a word, code or a placeholder, is forgotten at start; every secret keeps
    /// its placeholder.
    #[tokio::test]
    async fn remembered_values_that_are_no_secrets_are_forgotten_at_start() {
        let store = Store::open(&crate::temp_dir().join("journal.db")).await.unwrap();
        for (kind, placeholder, value) in [
            ("url_password", "cmmfrdot", "password"),
            ("url_password", "{qbmmwtzj},\\\"", "{password},\\\""),
            ("env", "ga.anhl.ngbzbhrrby(", "os.path.expanduser("),
            ("env", "rsjt_gjkqox_xxxx", "your_secret_xxxx"),
            ("assignment", "lkpw-rvx-dzc", "your-api-key"),
            ("assignment", "fgw_lxwthzba", "new_password"),
            ("prefixed_key", "saougg__DemICS__bqhdcukm", "module__T19VSG__variable"),
            ("gone", "cmmfrdot2", "password"),
        ] {
            store.remember(kind, placeholder, value).await.unwrap();
        }
        store
            .remember("url_password", "Qw7rTy2uIo", "Xk9qPz2mWv")
            .await
            .unwrap();
        // A key of pieces, judged without the dot between them, which a dotted name has.
        let sendgrid = "Kq7Lp2Xz9Rt4Wm8Nv3Bc6D.Hj5Fg1Sd8Az3Qw6Ex9Rt2Yu7Io4Pl0Mk5Nj8Hb3Gv6x";
        let sendgrid_placeholder = "Pw3Rt8Yu1Io6Az5Sx2Dc9F.Vf4Bg7Nh0Mj3Kl6Qa9Zs2Wx5Ed8Cr1Tg4Yh7Uj0Ik3z";
        store
            .remember("sendgrid", sendgrid_placeholder, sendgrid)
            .await
            .unwrap();
        let secrets = Secrets::load(store.clone()).await.unwrap();
        let mut text = json!("the password is Xk9qPz2mWv");
        secrets.hide_value(&mut text, &mut Hidden::default());
        assert_eq!(text, "the password is Qw7rTy2uIo");
        let left = store.hidden_secrets().await.unwrap();
        let left: Vec<_> = (left.iter()).map(|h| (&*h.kind, &*h.secret, &*h.placeholder)).collect();
        assert_eq!(
            left,
            [
                ("url_password", "Xk9qPz2mWv", "Qw7rTy2uIo"),
                ("sendgrid", sendgrid, sendgrid_placeholder)
            ]
        );
    }

    #[tokio::test]
    async fn unicode_escapes_in_json_text_stay_valid() {
        let secrets = secrets().await;
        for arguments in [
            r#"{"command": "psql postgres://app:Gr\u00fcnPassw0rd@db/app"}"#,
            r#"{"content": "X=1\nDB_PASSWORD=Bl\u00e4ttchen2024\n"}"#,
            r#"{"content": "X=1\nDB_PASSWORD=Bl\bttchen2024\f"}"#,
        ] {
            let mut hidden = Hidden::default();
            let mut sent = json!(arguments);
            assert!(secrets.hide_value(&mut sent, &mut hidden), "{arguments}");
            let sent = sent.as_str().unwrap();
            assert!(serde_json::from_str::<Value>(sent).is_ok(), "{sent}");
            assert_eq!(hidden.reveal_text(sent).as_deref(), Some(arguments));
        }
    }

    async fn revealed(chunks: Vec<ChatCompletionChunk>, hidden: &Hidden) -> Vec<ChatCompletionChunk> {
        let upstream: Chunks<ChatCompletionChunk> = Box::pin(futures_util::stream::iter(chunks.into_iter().map(Ok)));
        Revealed::new(upstream, hidden.clone())
            .map(Result::unwrap)
            .collect()
            .await
    }

    fn joined(chunks: &[ChatCompletionChunk], field: impl Fn(&Value) -> Option<String>) -> String {
        chunks
            .iter()
            .flat_map(|c| {
                serde_json::to_value(c).unwrap()["choices"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .filter_map(|choice| field(&choice["delta"]))
            .collect()
    }

    #[tokio::test]
    async fn placeholders_split_over_chunks_are_revealed() {
        let secrets = secrets().await;
        let (_, key, _) = samples().into_iter().find(|(kind, ..)| *kind == "github").unwrap();
        let original = format!("token {key} done");
        let mut hidden = Hidden::default();
        let mut value = json!(original);
        secrets.hide_value(&mut value, &mut hidden);
        let sent = value.as_str().unwrap().to_owned();

        for at in 1..sent.len() {
            let (a, b) = sent.split_at(at);
            let chunks = vec![
                chunk(json!({"index": 0, "delta": {"content": a}})),
                chunk(json!({"index": 0, "delta": {"content": b}})),
                chunk(json!({"index": 0, "delta": {}, "finish_reason": "stop"})),
            ];
            let out = revealed(chunks, &hidden).await;
            assert_eq!(
                joined(&out, |d| d["content"].as_str().map(str::to_owned)),
                original,
                "split at {at}"
            );
        }

        // In tool call arguments, and with a stream that ends without a finish.
        let arguments = serde_json::to_string(&json!({"token": key})).unwrap();
        let mut value = json!(arguments.clone());
        secrets.hide_value(&mut value, &mut Hidden::default());
        let sent = value.as_str().unwrap().to_owned();
        let (a, b) = sent.split_at(sent.find("ghp_").unwrap() + 3);
        let call =
            |args: &str| json!({"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": args}}]}});
        let arguments_of = |out: &[ChatCompletionChunk]| {
            joined(out, |d| {
                d["tool_calls"][0]["function"]["arguments"].as_str().map(str::to_owned)
            })
        };
        let out = revealed(vec![chunk(call(a)), chunk(call(b))], &hidden).await;
        assert_eq!(
            arguments_of(&out),
            arguments,
            "in tool call arguments, without a finish"
        );
        let out = revealed(vec![chunk(call(a))], &hidden).await;
        assert_eq!(arguments_of(&out), a, "held text comes in a last chunk");
    }
}
