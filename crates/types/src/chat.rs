//! `POST /chat/completions`.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use crate::{Endpoint, Extra, Number, Reported, Stop, StreamOptions, Streamed, Usage, Value};

/// A chat completion request.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    /// Output audio settings, required when `modalities` includes audio.
    pub audio: Option<AudioParams>,
    pub frequency_penalty: Option<f64>,
    /// Deprecated in favour of `tool_choice`.
    pub function_call: Option<FunctionCallChoice>,
    /// Deprecated in favour of `tools`.
    pub functions: Option<Vec<FunctionDefinition>>,
    /// Token ID to bias from -100 to 100.
    pub logit_bias: Option<HashMap<String, Number>>,
    pub logprobs: Option<bool>,
    pub top_logprobs: Option<u32>,
    /// Deprecated in favour of `max_completion_tokens`, but still widely used.
    pub max_tokens: Option<u32>,
    pub max_completion_tokens: Option<u32>,
    pub metadata: Option<HashMap<String, String>>,
    pub modalities: Option<Vec<Modality>>,
    /// Moderation of the input and output.
    pub moderation: Option<ModerationParams>,
    pub n: Option<u32>,
    pub parallel_tool_calls: Option<bool>,
    /// Predicted output, to speed up regeneration of mostly known content.
    pub prediction: Option<Prediction>,
    pub presence_penalty: Option<f64>,
    pub prompt_cache_key: Option<String>,
    pub prompt_cache_options: Option<PromptCacheOptions>,
    pub prompt_cache_retention: Option<PromptCacheRetention>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub response_format: Option<ResponseFormat>,
    pub safety_identifier: Option<String>,
    pub seed: Option<i64>,
    pub service_tier: Option<ServiceTier>,
    pub stop: Option<Stop>,
    pub store: Option<bool>,
    pub stream: Option<bool>,
    pub stream_options: Option<StreamOptions>,
    pub temperature: Option<f64>,
    pub tool_choice: Option<ToolChoice>,
    pub tools: Option<Vec<Tool>>,
    pub top_p: Option<f64>,
    /// Deprecated in favour of `safety_identifier` and `prompt_cache_key`.
    pub user: Option<String>,
    pub verbosity: Option<Verbosity>,
    pub web_search_options: Option<WebSearchOptions>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl ChatRequest {
    pub fn new(model: impl Into<String>, messages: Vec<Message>) -> Self {
        Self {
            model: model.into(),
            messages,
            ..Self::default()
        }
    }
}

impl Endpoint for ChatRequest {
    const PATH: &'static str = "/chat/completions";
    type Response = ChatCompletion;

    fn model_mut(&mut self) -> &mut String {
        &mut self.model
    }
}

impl Streamed for ChatRequest {
    type Chunk = ChatCompletionChunk;

    fn stream(&self) -> Option<bool> {
        self.stream
    }
    fn stream_mut(&mut self) -> &mut Option<bool> {
        &mut self.stream
    }
    fn stream_options_mut(&mut self) -> &mut Option<StreamOptions> {
        &mut self.stream_options
    }
    fn accumulate(response: &mut Option<ChatCompletion>, chunk: ChatCompletionChunk) {
        let whole = response.get_or_insert_with(|| ChatCompletion {
            id: String::new(),
            object: chat_completion(),
            created: chunk.created,
            model: String::new(),
            choices: Vec::new(),
            usage: None,
            system_fingerprint: None,
            service_tier: None,
            metadata: None,
            moderation: None,
            extra: Extra::new(),
        });
        if whole.id.is_empty() {
            whole.id = chunk.id;
        }
        if whole.model.is_empty() {
            whole.model = chunk.model;
        }
        if chunk.usage.is_some() {
            whole.usage = chunk.usage;
        }
        whole.system_fingerprint = chunk.system_fingerprint.or(whole.system_fingerprint.take());
        whole.service_tier = chunk.service_tier.or(whole.service_tier.take());
        whole.moderation = chunk.moderation.or(whole.moderation.take());
        crate::merge_extra(&mut whole.extra, chunk.extra);
        for piece in chunk.choices {
            let at = (whole.choices.iter().position(|c| c.index == piece.index)).unwrap_or_else(|| {
                whole.choices.push(Choice {
                    index: piece.index,
                    message: Message {
                        content: None,
                        ..Message::new(Role::Assistant, "")
                    },
                    finish_reason: None,
                    logprobs: None,
                    extra: Extra::new(),
                });
                whole.choices.len() - 1
            });
            let choice = &mut whole.choices[at];
            choice.finish_reason = piece.finish_reason.or(choice.finish_reason.take());
            crate::merge_extra(&mut choice.extra, piece.extra);
            if let Some(more) = piece.logprobs {
                let logprobs = choice.logprobs.get_or_insert_default();
                crate::extend(&mut logprobs.content, more.content);
                crate::extend(&mut logprobs.refusal, more.refusal);
            }
            accumulate_delta(&mut choice.message, piece.delta);
        }
        whole.choices.sort_by_key(|c| c.index);
    }

    fn into_chunk(response: ChatCompletion) -> ChatCompletionChunk {
        ChatCompletionChunk {
            id: response.id,
            object: chat_completion_chunk(),
            created: response.created,
            model: response.model,
            choices: response
                .choices
                .into_iter()
                .map(|choice| ChunkChoice {
                    index: choice.index,
                    delta: choice.message.into(),
                    finish_reason: choice.finish_reason,
                    logprobs: choice.logprobs,
                    extra: choice.extra,
                })
                .collect(),
            usage: response.usage,
            system_fingerprint: response.system_fingerprint,
            service_tier: response.service_tier,
            moderation: response.moderation,
            obfuscation: None,
            extra: {
                let mut extra = response.extra;
                if let Some(metadata) = response.metadata {
                    extra.insert("metadata".into(), serde_json::to_value(metadata).unwrap_or_default());
                }
                extra
            },
        }
    }
}

impl From<Message> for Delta {
    /// The whole message as one increment.
    fn from(message: Message) -> Self {
        let mut extra = message.extra;
        if let Some(annotations) = message.annotations {
            extra.insert(
                "annotations".into(),
                serde_json::to_value(annotations).unwrap_or_default(),
            );
        }
        let tool_calls = message.tool_calls.map(|calls| {
            calls
                .into_iter()
                .zip(0..)
                .map(|(call, index)| {
                    let mut delta = match call {
                        ToolCall::Function { id, function, extra } => ToolCallDelta {
                            id: Some(id),
                            kind: Some("function".into()),
                            function: Some(FunctionCallDelta {
                                name: Some(function.name),
                                arguments: Some(function.arguments),
                                extra: function.extra,
                            }),
                            extra,
                            ..ToolCallDelta::default()
                        },
                        ToolCall::Custom { id, custom, extra } => ToolCallDelta {
                            id: Some(id),
                            kind: Some("custom".into()),
                            custom: Some(CustomToolCallDelta {
                                name: Some(custom.name),
                                input: Some(custom.input),
                                extra: custom.extra,
                            }),
                            extra,
                            ..ToolCallDelta::default()
                        },
                        ToolCall::Other(value) => serde_json::from_value(value).unwrap_or_default(),
                    };
                    delta.index = Some(index);
                    delta
                })
                .collect()
        });
        Self {
            role: Some(message.role),
            name: message.name,
            content: message.content.as_ref().map(Content::text),
            refusal: message.refusal,
            tool_calls,
            audio: message.audio.map(|audio| AudioDelta {
                id: Some(audio.id),
                data: audio.data,
                expires_at: audio.expires_at,
                transcript: audio.transcript,
                extra: audio.extra,
            }),
            function_call: message.function_call.map(|call| FunctionCallDelta {
                name: Some(call.name),
                arguments: Some(call.arguments),
                extra: call.extra,
            }),
            extra,
        }
    }
}

open_enum! {
    /// The author of a message.
    Role {
        System = "system",
        Developer = "developer",
        User = "user",
        Assistant = "assistant",
        Tool = "tool",
        Function = "function",
    }
}

/// A message of a conversation, in a request or in a response.
///
/// One struct covers all roles; the role decides which fields apply.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Option<Content>,
    /// A name to tell participants of the same role apart.
    pub name: Option<String>,
    /// An assistant's refusal.
    pub refusal: Option<String>,
    /// The tools an assistant calls.
    pub tool_calls: Option<Vec<ToolCall>>,
    /// The tool call that a tool message answers.
    pub tool_call_id: Option<String>,
    /// Audio output of an assistant.
    pub audio: Option<Audio>,
    /// Citations of an assistant, for example from web search.
    pub annotations: Option<Vec<Annotation>>,
    /// Deprecated in favour of `tool_calls`.
    pub function_call: Option<FunctionCall>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Message {
    /// A message with only a role and content.
    pub fn new(role: Role, content: impl Into<Content>) -> Self {
        Self {
            role,
            content: Some(content.into()),
            name: None,
            refusal: None,
            tool_calls: None,
            tool_call_id: None,
            audio: None,
            annotations: None,
            function_call: None,
            extra: Extra::new(),
        }
    }

    pub fn user(content: impl Into<Content>) -> Self {
        Self::new(Role::User, content)
    }

    /// Turns content made only of text parts, none a cache breakpoint, into a string.
    pub fn flatten_text(&mut self) {
        if let Some(Content::Parts(parts)) = &self.content
            && parts.iter().all(|p| {
                matches!(
                    p,
                    ContentPart::Text {
                        prompt_cache_breakpoint: None,
                        ..
                    }
                )
            })
        {
            self.content = self.content.as_ref().map(|content| Content::Text(content.text()));
        }
    }
}

/// The content of a message: text or a list of parts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Content {
    Text(String),
    Parts(Vec<ContentPart>),
}

impl Content {
    /// The text, with the text parts joined.
    pub fn text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Parts(parts) => (parts.iter())
                .filter_map(|part| match part {
                    ContentPart::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect(),
        }
    }
}

impl ContentPart {
    /// Where a provider may end a prompt cache, after this part; the parts that cannot say
    /// so have none.
    pub fn prompt_cache_breakpoint(&self) -> Option<&PromptCacheBreakpoint> {
        match self {
            Self::Text {
                prompt_cache_breakpoint: at,
                ..
            }
            | Self::ImageUrl {
                prompt_cache_breakpoint: at,
                ..
            }
            | Self::InputAudio {
                prompt_cache_breakpoint: at,
                ..
            }
            | Self::File {
                prompt_cache_breakpoint: at,
                ..
            } => at.as_ref(),
            Self::Refusal { .. } | Self::Other(_) => None,
        }
    }

    /// Takes out where a provider may end a prompt cache, after this part.
    pub fn take_prompt_cache_breakpoint(&mut self) -> Option<PromptCacheBreakpoint> {
        match self {
            Self::Text {
                prompt_cache_breakpoint: at,
                ..
            }
            | Self::ImageUrl {
                prompt_cache_breakpoint: at,
                ..
            }
            | Self::InputAudio {
                prompt_cache_breakpoint: at,
                ..
            }
            | Self::File {
                prompt_cache_breakpoint: at,
                ..
            } => at.take(),
            Self::Refusal { .. } | Self::Other(_) => None,
        }
    }
}

impl From<String> for Content {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<&str> for Content {
    fn from(text: &str) -> Self {
        Self::Text(text.to_owned())
    }
}

/// One part of a message's content.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        text: String,
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
        #[serde(flatten)]
        extra: Extra,
    },
    ImageUrl {
        image_url: ImageUrl,
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
        #[serde(flatten)]
        extra: Extra,
    },
    InputAudio {
        input_audio: InputAudio,
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
        #[serde(flatten)]
        extra: Extra,
    },
    File {
        file: File,
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
        #[serde(flatten)]
        extra: Extra,
    },
    Refusal {
        refusal: String,
        #[serde(flatten)]
        extra: Extra,
    },
    /// A part this crate does not know.
    #[serde(untagged)]
    Other(Value),
}

/// An image input.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageUrl {
    /// A URL or a base64 `data:` URL.
    pub url: String,
    pub detail: Option<ImageDetail>,
    #[serde(flatten)]
    pub extra: Extra,
}

open_enum! {
    /// How closely the model looks at an image.
    ImageDetail {
        Auto = "auto",
        Low = "low",
        High = "high",
        Original = "original",
    }
}

/// The end of a prompt prefix that the provider caches.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromptCacheBreakpoint {
    /// Always `explicit`.
    pub mode: String,
    /// The minimum lifetime, such as `30m` or `12h`.
    pub ttl: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// How the provider caches prompt prefixes.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PromptCacheOptions {
    /// The minimum lifetime of cache entries, such as `30m`.
    pub ttl: Option<String>,
    /// `implicit` or `explicit` breakpoints.
    pub mode: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

open_enum! {
    /// How long cached prompt prefixes are kept.
    PromptCacheRetention {
        InMemory = "in_memory",
        Day = "24h",
    }
}

/// An audio input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputAudio {
    /// Base64 encoded audio.
    pub data: String,
    /// The encoding, such as `wav` or `mp3`.
    pub format: String,
    #[serde(flatten)]
    pub extra: Extra,
}

/// A file input.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct File {
    /// Base64 encoded file content.
    pub file_data: Option<String>,
    pub file_id: Option<String>,
    pub filename: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Audio output of an assistant message.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Audio {
    /// Refers to the audio of an earlier response in a multi-turn conversation.
    pub id: String,
    /// Base64 encoded audio.
    pub data: Option<String>,
    pub expires_at: Option<u64>,
    pub transcript: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// A citation in an assistant message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Annotation {
    UrlCitation {
        url_citation: UrlCitation,
        #[serde(flatten)]
        extra: Extra,
    },
    /// An annotation this crate does not know.
    #[serde(untagged)]
    Other(Value),
}

/// A cited web page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UrlCitation {
    pub start_index: u32,
    pub end_index: u32,
    pub title: String,
    pub url: String,
    #[serde(flatten)]
    pub extra: Extra,
}

/// A tool call of an assistant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolCall {
    Function {
        id: String,
        function: FunctionCall,
        #[serde(flatten)]
        extra: Extra,
    },
    Custom {
        id: String,
        custom: CustomToolCall,
        #[serde(flatten)]
        extra: Extra,
    },
    /// A tool call this crate does not know.
    #[serde(untagged)]
    Other(Value),
}

/// A call of a function tool.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    /// The arguments as JSON text, as generated by the model.
    pub arguments: String,
    #[serde(flatten)]
    pub extra: Extra,
}

/// A call of a custom tool.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CustomToolCall {
    pub name: String,
    pub input: String,
    #[serde(flatten)]
    pub extra: Extra,
}

/// A tool that the model can call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Tool {
    Function {
        function: FunctionDefinition,
        #[serde(flatten)]
        extra: Extra,
    },
    Custom {
        custom: CustomTool,
        #[serde(flatten)]
        extra: Extra,
    },
    /// A tool this crate does not know.
    #[serde(untagged)]
    Other(Value),
}

impl Tool {
    pub fn function(function: FunctionDefinition) -> Self {
        Self::Function {
            function,
            extra: Extra::new(),
        }
    }

    /// The name that the model calls it by, if this crate knows its kind.
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Function { function, .. } => Some(&function.name),
            Self::Custom { custom, .. } => Some(&custom.name),
            Self::Other(_) => None,
        }
    }
}

/// A function that the model can call.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FunctionDefinition {
    pub name: String,
    pub description: Option<String>,
    /// The arguments as JSON Schema.
    pub parameters: Option<Value>,
    pub strict: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// A tool that takes free-form text input.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CustomTool {
    pub name: String,
    pub description: Option<String>,
    /// The input format: free text or a grammar.
    pub format: Option<CustomToolFormat>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// The input format of a custom tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CustomToolFormat {
    Text {
        #[serde(flatten)]
        extra: Extra,
    },
    Grammar {
        grammar: Grammar,
        #[serde(flatten)]
        extra: Extra,
    },
    /// A format this crate does not know.
    #[serde(untagged)]
    Other(Value),
}

/// A grammar that constrains the input of a custom tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Grammar {
    pub definition: String,
    /// `lark` or `regex`.
    pub syntax: String,
    #[serde(flatten)]
    pub extra: Extra,
}

/// A function the model must call, in the deprecated `function_call` parameter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FunctionCallChoice {
    /// `none` or `auto`.
    Mode(ToolChoiceMode),
    Named(ToolName),
}

/// Which tool the model calls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolChoice {
    Mode(ToolChoiceMode),
    Named(NamedToolChoice),
}

open_enum! {
    /// Whether the model calls tools.
    ToolChoiceMode {
        None = "none",
        Auto = "auto",
        Required = "required",
    }
}

/// A specific tool or set of tools that the model must use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NamedToolChoice {
    Function {
        function: ToolName,
        #[serde(flatten)]
        extra: Extra,
    },
    Custom {
        custom: ToolName,
        #[serde(flatten)]
        extra: Extra,
    },
    AllowedTools {
        allowed_tools: AllowedTools,
        #[serde(flatten)]
        extra: Extra,
    },
    /// A choice this crate does not know.
    #[serde(untagged)]
    Other(Value),
}

/// The name of a tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolName {
    pub name: String,
    #[serde(flatten)]
    pub extra: Extra,
}

/// A subset of the tools that the model may use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllowedTools {
    /// `auto` or `required`.
    pub mode: ToolChoiceMode,
    pub tools: Vec<Value>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// The format of the model's output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseFormat {
    Text {
        #[serde(flatten)]
        extra: Extra,
    },
    /// Some providers take a `schema` member here.
    JsonObject {
        #[serde(flatten)]
        extra: Extra,
    },
    JsonSchema {
        json_schema: JsonSchema,
        #[serde(flatten)]
        extra: Extra,
    },
    /// A format this crate does not know.
    #[serde(untagged)]
    Other(Value),
}

/// A JSON Schema for structured output.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct JsonSchema {
    pub name: String,
    pub description: Option<String>,
    pub schema: Option<Value>,
    pub strict: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Predicted output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Prediction {
    Content {
        content: Content,
        #[serde(flatten)]
        extra: Extra,
    },
    /// A prediction this crate does not know.
    #[serde(untagged)]
    Other(Value),
}

/// Output audio settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioParams {
    pub voice: Voice,
    pub format: String,
    #[serde(flatten)]
    pub extra: Extra,
}

/// A built-in voice by name, or a custom voice by ID.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Voice {
    Named(String),
    Custom {
        id: String,
        #[serde(flatten)]
        extra: Extra,
    },
}

/// Web search settings.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WebSearchOptions {
    /// `low`, `medium` or `high`.
    pub search_context_size: Option<String>,
    pub user_location: Option<UserLocation>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Where the user is, to localize web search.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UserLocation {
    /// Always `approximate`.
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub approximate: Option<ApproximateLocation>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// An approximate location.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ApproximateLocation {
    /// A two-letter ISO country code.
    pub country: Option<String>,
    pub region: Option<String>,
    pub city: Option<String>,
    /// An IANA time zone.
    pub timezone: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Moderation of a request's input and output.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModerationParams {
    /// The moderation model, such as `omni-moderation-latest`.
    pub model: String,
    pub policy: Option<ModerationPolicy>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// What moderation does with input and output.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModerationPolicy {
    pub input: Option<ModerationConfig>,
    pub output: Option<ModerationConfig>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// What moderation does with one side of a conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModerationConfig {
    pub mode: ModerationMode,
    #[serde(flatten)]
    pub extra: Extra,
}

open_enum! {
    /// Whether moderation only scores content or also blocks it.
    ModerationMode {
        Score = "score",
        Block = "block",
    }
}

/// The moderation results of a completion.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Moderation {
    pub input: Option<ModerationOutcome>,
    pub output: Option<ModerationOutcome>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// The moderation of one side of a conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModerationOutcome {
    ModerationResults {
        model: String,
        results: Vec<ModerationResult>,
        #[serde(flatten)]
        extra: Extra,
    },
    Error {
        code: String,
        message: String,
        #[serde(flatten)]
        extra: Extra,
    },
    /// An outcome this crate does not know.
    #[serde(untagged)]
    Other(Value),
}

/// One moderation result.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModerationResult {
    /// Always `moderation_result`.
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub model: Option<String>,
    pub flagged: bool,
    #[serde(default)]
    pub categories: HashMap<String, bool>,
    #[serde(default)]
    pub category_scores: HashMap<String, f64>,
    #[serde(default)]
    pub category_applied_input_types: HashMap<String, Vec<String>>,
    #[serde(flatten)]
    pub extra: Extra,
}

open_enum! {
    /// An output modality.
    Modality {
        Text = "text",
        Audio = "audio",
    }
}

open_enum! {
    /// How much a reasoning model thinks.
    ReasoningEffort {
        None = "none",
        Minimal = "minimal",
        Low = "low",
        Medium = "medium",
        High = "high",
        Xhigh = "xhigh",
        Max = "max",
    }
}

open_enum! {
    /// The processing tier.
    ServiceTier {
        Auto = "auto",
        Default = "default",
        Flex = "flex",
        Scale = "scale",
        Priority = "priority",
        Fast = "fast",
    }
}

open_enum! {
    /// How long the answer is.
    Verbosity {
        Low = "low",
        Medium = "medium",
        High = "high",
    }
}

open_enum! {
    /// Why the model stopped.
    FinishReason {
        Stop = "stop",
        Length = "length",
        ToolCalls = "tool_calls",
        ContentFilter = "content_filter",
        FunctionCall = "function_call",
    }
}

/// A chat completion.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatCompletion {
    #[serde(default)]
    pub id: String,
    #[serde(default = "chat_completion")]
    pub object: String,
    /// Unix time in seconds.
    #[serde(default)]
    pub created: u64,
    #[serde(default)]
    pub model: String,
    pub choices: Vec<Choice>,
    pub usage: Option<Usage>,
    pub system_fingerprint: Option<String>,
    pub service_tier: Option<ServiceTier>,
    pub metadata: Option<HashMap<String, String>>,
    pub moderation: Option<Moderation>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Reported for ChatCompletion {
    fn id(&self) -> &str {
        &self.id
    }
    fn model_mut(&mut self) -> &mut String {
        &mut self.model
    }
    fn usage_mut(&mut self) -> &mut Option<Usage> {
        &mut self.usage
    }
    fn has_choices(&self) -> bool {
        !self.choices.is_empty()
    }
    fn finish_reasons(&self) -> impl Iterator<Item = (u32, &FinishReason)> {
        (self.choices.iter()).filter_map(|choice| Some((choice.index, choice.finish_reason.as_ref()?)))
    }
    fn extras(&self) -> impl Iterator<Item = &Extra> {
        self.choices.iter().map(|choice| &choice.message.extra)
    }
    fn refusal(&self) -> Option<&str> {
        (self.choices.iter()).find_map(|choice| choice.message.refusal.as_deref().filter(|r| !r.is_empty()))
    }
    fn contents(&self) -> impl Iterator<Item = Option<&str>> {
        (self.choices.iter()).map(|choice| {
            let message = &choice.message;
            let calls = message.tool_calls.as_ref().is_some_and(|calls| !calls.is_empty());
            match &message.content {
                _ if calls || message.function_call.is_some() || message.audio.is_some() => None,
                None => Some(""),
                Some(Content::Text(text)) => Some(text.as_str()),
                Some(Content::Parts(_)) => None,
            }
        })
    }
    fn service_tier(&self) -> Option<&ServiceTier> {
        self.service_tier.as_ref()
    }
}

/// One generated answer.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    #[serde(default)]
    pub index: u32,
    pub message: Message,
    pub finish_reason: Option<FinishReason>,
    pub logprobs: Option<Logprobs>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Log probabilities of the generated tokens.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Logprobs {
    pub content: Option<Vec<TokenLogprob>>,
    pub refusal: Option<Vec<TokenLogprob>>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// The log probability of a token and its most likely alternatives.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenLogprob {
    pub token: String,
    pub logprob: f64,
    pub bytes: Option<Vec<u8>>,
    #[serde(default)]
    pub top_logprobs: Vec<TopLogprob>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// An alternative token.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TopLogprob {
    pub token: String,
    pub logprob: f64,
    pub bytes: Option<Vec<u8>>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// One event of a streamed chat completion.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatCompletionChunk {
    #[serde(default)]
    pub id: String,
    #[serde(default = "chat_completion_chunk")]
    pub object: String,
    #[serde(default)]
    pub created: u64,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub choices: Vec<ChunkChoice>,
    /// Only in the last chunk, and only if requested with `include_usage`.
    pub usage: Option<Usage>,
    pub system_fingerprint: Option<String>,
    pub service_tier: Option<ServiceTier>,
    pub moderation: Option<Moderation>,
    pub obfuscation: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Reported for ChatCompletionChunk {
    fn id(&self) -> &str {
        &self.id
    }
    fn model_mut(&mut self) -> &mut String {
        &mut self.model
    }
    fn usage_mut(&mut self) -> &mut Option<Usage> {
        &mut self.usage
    }
    fn has_choices(&self) -> bool {
        !self.choices.is_empty()
    }
    fn finish_reasons(&self) -> impl Iterator<Item = (u32, &FinishReason)> {
        (self.choices.iter()).filter_map(|choice| Some((choice.index, choice.finish_reason.as_ref()?)))
    }
    fn extras(&self) -> impl Iterator<Item = &Extra> {
        self.choices.iter().map(|choice| &choice.delta.extra)
    }
    fn service_tier(&self) -> Option<&ServiceTier> {
        self.service_tier.as_ref()
    }
}

/// The increment of one answer in a chunk.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChunkChoice {
    #[serde(default)]
    pub index: u32,
    #[serde(default)]
    pub delta: Delta,
    pub finish_reason: Option<FinishReason>,
    pub logprobs: Option<Logprobs>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// The increment of a message.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Delta {
    pub role: Option<Role>,
    /// The author's name, which MiniMax sends in every chunk.
    pub name: Option<String>,
    pub content: Option<String>,
    pub refusal: Option<String>,
    pub tool_calls: Option<Vec<ToolCallDelta>>,
    pub audio: Option<AudioDelta>,
    /// Deprecated in favour of `tool_calls`.
    pub function_call: Option<FunctionCallDelta>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// The increment of a tool call. Chunks with the same `index` build one call.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolCallDelta {
    pub index: Option<u32>,
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub function: Option<FunctionCallDelta>,
    pub custom: Option<CustomToolCallDelta>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// The increment of a function call.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FunctionCallDelta {
    pub name: Option<String>,
    pub arguments: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// The increment of a custom tool call.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CustomToolCallDelta {
    pub name: Option<String>,
    pub input: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// The increment of audio output.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AudioDelta {
    pub id: Option<String>,
    pub data: Option<String>,
    pub expires_at: Option<u64>,
    pub transcript: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Adds the increment of a message to the message.
fn accumulate_delta(message: &mut Message, delta: Delta) {
    if let Some(role) = delta.role {
        message.role = role;
    }
    message.name = delta.name.or(message.name.take());
    if let Some(text) = delta.content {
        match &mut message.content {
            Some(Content::Text(content)) => content.push_str(&text),
            _ => message.content = Some(Content::Text(text)),
        }
    }
    crate::append(&mut message.refusal, delta.refusal);
    for call in delta.tool_calls.into_iter().flatten() {
        let calls = message.tool_calls.get_or_insert_default();
        let at = call.index.unwrap_or_default() as usize;
        if calls.len() <= at {
            calls.resize_with(at + 1, || ToolCall::Function {
                id: String::new(),
                function: FunctionCall::default(),
                extra: Extra::new(),
            });
        }
        if call.kind.as_deref() == Some("custom") && !matches!(calls[at], ToolCall::Custom { .. }) {
            calls[at] = ToolCall::Custom {
                id: String::new(),
                custom: CustomToolCall::default(),
                extra: Extra::new(),
            };
        }
        match &mut calls[at] {
            ToolCall::Function { id, function, extra } => {
                if let Some(more) = call.id {
                    id.push_str(&more);
                }
                if let Some(more) = call.function {
                    function.name.push_str(&more.name.unwrap_or_default());
                    function.arguments.push_str(&more.arguments.unwrap_or_default());
                    crate::merge_extra(&mut function.extra, more.extra);
                }
                crate::merge_extra(extra, call.extra);
            }
            ToolCall::Custom { id, custom, extra } => {
                if let Some(more) = call.id {
                    id.push_str(&more);
                }
                if let Some(more) = call.custom {
                    custom.name.push_str(&more.name.unwrap_or_default());
                    custom.input.push_str(&more.input.unwrap_or_default());
                    crate::merge_extra(&mut custom.extra, more.extra);
                }
                crate::merge_extra(extra, call.extra);
            }
            ToolCall::Other(_) => {}
        }
    }
    if let Some(more) = delta.function_call {
        let call = message.function_call.get_or_insert_default();
        call.name.push_str(&more.name.unwrap_or_default());
        call.arguments.push_str(&more.arguments.unwrap_or_default());
        crate::merge_extra(&mut call.extra, more.extra);
    }
    if let Some(more) = delta.audio {
        let audio = message.audio.get_or_insert_default();
        if let Some(id) = more.id {
            audio.id = id;
        }
        crate::append(&mut audio.data, more.data);
        crate::append(&mut audio.transcript, more.transcript);
        audio.expires_at = more.expires_at.or(audio.expires_at);
        crate::merge_extra(&mut audio.extra, more.extra);
    }
    crate::append_extra(&mut message.extra, delta.extra);
}

fn chat_completion() -> String {
    "chat.completion".into()
}

fn chat_completion_chunk() -> String {
    "chat.completion.chunk".into()
}
