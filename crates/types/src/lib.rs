//! Wire types of the OpenAI-compatible HTTP API, and of System One's decisions.
//!
//! The types follow the OpenAI API reference, and TypeSafe's for decisions, and are
//! lossless: each object keeps the fields it does not know in `extra`, and each
//! enumeration keeps the values it does not know in an `Other` variant. JSON that goes
//! through these types serializes back to the same value, apart from `null` members, and
//! required members that a provider left out, which get their defaults. So provider
//! extensions pass through a gateway unchanged.

/// A string enumeration that accepts values it does not know as `Other`.
macro_rules! open_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident = $value:literal,)* }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub enum $name {
            $($(#[$vmeta])* $variant,)*
            /// A value this crate does not know.
            Other(String),
        }

        impl $name {
            /// The wire value.
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $value,)*
                    Self::Other(value) => value,
                }
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                match value {
                    $($value => Self::$variant,)*
                    other => Self::Other(other.to_owned()),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct Visitor;
                impl serde::de::Visitor<'_> for Visitor {
                    type Value = $name;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("a string")
                    }
                    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<$name, E> {
                        Ok(value.into())
                    }
                }
                deserializer.deserialize_str(Visitor)
            }
        }
    };
}

mod chat;
mod completion;
mod decision;
mod error;
mod model;
mod usage;

pub use chat::*;
pub use completion::*;
pub use decision::*;
pub use error::*;
pub use model::*;
pub use serde_json::{Map, Number, Value};
pub use usage::*;

/// Fields of an object that this crate does not model.
pub type Extra = Map<String, Value>;

/// The fields that carry the text of an answer, which streams send in pieces: content,
/// refusals, reasoning as `reasoning` and as `reasoning_content`, the arguments and input
/// of tool calls, the text of legacy completions, summaries of reasoning and transcripts
/// of audio.
pub const TEXT_FIELDS: &[&str] = &[
    "content",
    "refusal",
    "reasoning",
    "reasoning_content",
    "arguments",
    "input",
    "text",
    "summary",
    "transcript",
];

/// Merges fields that this crate does not model from a later chunk: later values
/// replace earlier ones, as for fields that providers repeat in every chunk.
pub(crate) fn merge_extra(into: &mut Extra, from: Extra) {
    into.extend(from.into_iter().filter(|(_, value)| !value.is_null()));
}

/// Merges increments of a message that this crate does not model, such as streamed
/// reasoning: text is appended, lists are extended, and anything else replaces the
/// earlier value.
pub(crate) fn append_extra(into: &mut Extra, from: Extra) {
    for (key, value) in from {
        match (into.get_mut(&key), value) {
            (Some(Value::String(text)), Value::String(more)) => text.push_str(&more),
            (Some(Value::Array(items)), Value::Array(more)) => items.extend(more),
            (_, Value::Null) => {}
            (_, value) => {
                into.insert(key, value);
            }
        }
    }
}

/// Extends a list with the items of a later piece.
pub(crate) fn extend<T>(into: &mut Option<Vec<T>>, more: Option<Vec<T>>) {
    if let Some(more) = more {
        into.get_or_insert_default().extend(more);
    }
}

/// Appends a streamed piece to an optional string.
pub(crate) fn append(text: &mut Option<String>, piece: Option<String>) {
    if let Some(piece) = piece {
        text.get_or_insert_default().push_str(&piece);
    }
}

/// An endpoint of models, identified by its request body.
///
/// The response type follows from the request type, so one generic client and one
/// generic server cover every endpoint.
pub trait Endpoint: Clone + serde::Serialize + serde::de::DeserializeOwned + Send + 'static {
    /// The path below the API base URL, such as `/chat/completions`.
    const PATH: &'static str;
    /// The body of a response without streaming.
    type Response: Reported;

    /// The requested model.
    fn model_mut(&mut self) -> &mut String;
}

/// An endpoint that generates text, which it may stream: chat and text completions.
pub trait Streamed: Endpoint {
    /// One server-sent event of a streamed response.
    type Chunk: Reported + Clone;

    /// Whether the response is streamed, if the request says.
    fn stream(&self) -> Option<bool>;
    /// Whether the response is streamed.
    fn stream_mut(&mut self) -> &mut Option<bool>;
    /// Options for a streamed response.
    fn stream_options_mut(&mut self) -> &mut Option<StreamOptions>;
    /// A whole response as one chunk, for a stream that the provider answered whole.
    fn into_chunk(response: Self::Response) -> Self::Chunk;
    /// Adds a chunk to the response that the chunks before it make up, so a stream
    /// can be assembled into a whole response.
    fn accumulate(response: &mut Option<Self::Response>, chunk: Self::Chunk);
}

/// A response or chunk that can report token usage, and the choices it holds, if it holds
/// any: a decision holds none.
pub trait Reported: serde::Serialize + serde::de::DeserializeOwned + Send + Unpin + 'static {
    /// The ID that the provider gave the response.
    fn id(&self) -> &str;
    /// The model that answered.
    fn model_mut(&mut self) -> &mut String;
    /// The token usage, if the object reports it.
    fn usage_mut(&mut self) -> &mut Option<Usage>;
    /// Whether the object has choices; the final usage chunk of a stream has none.
    fn has_choices(&self) -> bool {
        false
    }
    /// Why each choice that ended stopped, by the choice's index.
    fn finish_reasons(&self) -> impl Iterator<Item = (u32, &FinishReason)> {
        std::iter::empty()
    }
    /// The first refusal that a choice holds, such as OpenAI's for structured outputs.
    fn refusal(&self) -> Option<&str> {
        None
    }
    /// The text of each choice without its reasoning, or `None` for a choice that holds
    /// more than text, such as tool calls. Only chats tell: a text completion continues a
    /// text, and may end empty on purpose, as fill-in-the-middle does where nothing fits.
    fn contents(&self) -> impl Iterator<Item = Option<&str>> {
        std::iter::once(None)
    }
    /// The fields of each choice's message or delta that this crate does not model, such
    /// as providers' `reasoning_details`.
    fn extras(&self) -> impl Iterator<Item = &Extra> {
        std::iter::empty()
    }
    /// The tier that processed the request, if the provider tells.
    fn service_tier(&self) -> Option<&ServiceTier> {
        None
    }
}

/// Options for a streamed response.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StreamOptions {
    /// Send a final chunk with the token usage of the whole request.
    pub include_usage: Option<bool>,
    /// Pad chunks with random characters against side-channel attacks.
    pub include_obfuscation: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Up to four sequences where the model stops generating.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum Stop {
    One(String),
    Many(Vec<String>),
}
