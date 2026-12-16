//! What a request uses and what an endpoint supports.

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;

use serde::{Deserialize, Serialize};
use slopfarm_types::{
    ChatCompletionChunk, ChatRequest, CompletionRequest, Content, ContentPart, DecisionRequest, Endpoint, Message,
    Modality, NamedToolChoice, ResponseFormat, Role, Streamed, Tool, ToolChoice, ToolChoiceMode,
};
use tokio::time::Instant;

use crate::dialect::stable_hash;
use crate::normalize::Normalize;
use crate::{Chunks, Client, Dialect, Error};

/// A part of the API, OpenAI's or System One's, that an endpoint may lack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Feature {
    /// Streamed answers.
    Streaming,
    /// Answers in one piece, without streaming.
    WholeAnswers,
    /// A final usage chunk in streams, `stream_options.include_usage`.
    StreamUsage,
    /// `n` above 1.
    MultipleChoices,
    /// Stop sequences, `stop`.
    Stop,
    Seed,
    LogitBias,
    /// `frequency_penalty` and `presence_penalty`.
    Penalties,
    /// `temperature` and `top_p`.
    Sampling,
    /// `logprobs` and `top_logprobs`.
    Logprobs,
    ReasoningEffort,
    Verbosity,
    ServiceTier,
    /// Predicted outputs, `prediction`.
    Prediction,
    /// `prompt_cache_key`, `prompt_cache_retention`, `prompt_cache_options` and
    /// `prompt_cache_breakpoint` on content parts.
    PromptCaching,
    /// `user` and `safety_identifier`.
    EndUserIds,
    Metadata,
    /// Stored completions, `store`.
    Store,
    Moderation,
    WebSearch,
    /// `response_format` of type `json_object`.
    JsonObject,
    /// `response_format` of type `json_schema`.
    JsonSchema,
    /// Audio answers: `modalities` with audio, and `audio`.
    AudioOutput,
    Tools,
    /// Tools with `strict: true`, whose arguments must match their schema.
    StrictTools,
    /// `tool_choice`. Without it the gateway drops `auto`, removes the tools for `none`
    /// and narrows them for `allowed_tools`; only a forced call is refused.
    ToolChoice,
    /// A `tool_choice` of `allowed_tools`; without it the gateway narrows the tools.
    AllowedTools,
    ParallelToolCalls,
    /// The deprecated `functions` and `function_call`.
    Functions,
    /// Image parts in messages.
    Images,
    /// Images by http(s) URL instead of as `data:` URLs. Without it the gateway fetches
    /// the images and sends them inline.
    RemoteImages,
    /// Structured output (`json_object`, `json_schema`) in streamed answers.
    StructuredStreaming,
    /// Audio parts in messages.
    AudioInput,
    /// File parts in messages.
    Files,
    /// Message content as a list of parts instead of a string.
    ContentParts,
    /// The `developer` role.
    DeveloperRole,
    /// `name` on messages.
    MessageNames,
    /// The `max_completion_tokens` limit.
    MaxCompletionTokens,
    /// The `max_tokens` limit of chat completions, which OpenAI's reasoning models reject.
    /// Text completions have no other limit.
    MaxTokens,
    /// The chat completion endpoint, `/chat/completions`, which decision models lack.
    ChatCompletions,
    /// The legacy text completion endpoint, `/completions`.
    TextCompletions,
    /// Decisions in System One's shape, `/systemone`, which only decision models take.
    Decisions,
    /// Fill-in-the-middle in text completions, `suffix`.
    Suffix,
    /// Text completions that repeat the prompt, `echo`.
    Echo,
    /// Text completions that pick the best of several, `best_of`.
    BestOf,
}

/// The name in configuration files and messages, such as `multiple_choices`.
impl fmt::Display for Feature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        crate::serde_name(self, f)
    }
}

/// What an endpoint supports: everything except the features it lacks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Capabilities {
    lacks: BTreeSet<Feature>,
}

impl Capabilities {
    /// Everything except `features`.
    pub fn without(features: impl IntoIterator<Item = Feature>) -> Self {
        Self {
            lacks: features.into_iter().collect(),
        }
    }

    pub fn supports(&self, feature: Feature) -> bool {
        !self.lacks.contains(&feature)
    }

    /// The features the endpoint lacks.
    pub fn lacks(&self) -> impl Iterator<Item = Feature> + '_ {
        self.lacks.iter().copied()
    }

    /// Marks features as missing.
    pub fn remove(&mut self, features: impl IntoIterator<Item = Feature>) {
        self.lacks.extend(features);
    }

    /// Marks features as present.
    pub fn add(&mut self, features: impl IntoIterator<Item = Feature>) {
        for feature in features {
            self.lacks.remove(&feature);
        }
    }

    /// The first feature of `used` that the endpoint lacks.
    pub fn first_missing(&self, used: impl IntoIterator<Item = Feature>) -> Option<Feature> {
        used.into_iter().find(|feature| !self.supports(*feature))
    }
}

/// A request body as it goes over the wire.
pub trait Wire: Endpoint<Response: Normalize> {
    /// The endpoint, as the feature that providers and models may lack, such as decisions.
    const ENDPOINT: Feature;

    /// The features the request uses, apart from streaming, which depends on how it is sent.
    fn features(&self) -> BTreeSet<Feature>;

    /// The request as the dialect spells it, if that differs: in the names and shapes
    /// the provider takes, and where it takes fewer values, with the nearest it takes.
    fn spell(&self, _: Dialect) -> Option<Self> {
        None
    }

    /// What groups the requests that a provider should serve from one prompt cache.
    fn session(&self) -> Option<u64> {
        None
    }

    /// Streams the request from a provider that speaks only the Responses API, whose first
    /// event may take until `start`; a request that has no form there fails.
    fn respond(
        &self,
        _client: &Client,
        _start: Instant,
    ) -> impl Future<Output = Result<Chunks<Self::Chunk>, Error>> + Send
    where
        Self: Streamed,
    {
        async { Err(Error::Unsupported(Self::ENDPOINT)) }
    }

    /// The features a request sent this way uses.
    fn features_when(&self, streaming: bool) -> BTreeSet<Feature> {
        let mut used = self.features();
        used.insert(if streaming {
            Feature::Streaming
        } else {
            Feature::WholeAnswers
        });
        if streaming && (used.contains(&Feature::JsonObject) || used.contains(&Feature::JsonSchema)) {
            used.insert(Feature::StructuredStreaming);
        }
        used
    }
}

impl Wire for ChatRequest {
    const ENDPOINT: Feature = Feature::ChatCompletions;

    fn spell(&self, dialect: Dialect) -> Option<Self> {
        dialect.spell_chat(self)
    }

    fn respond(
        &self,
        client: &Client,
        start: Instant,
    ) -> impl Future<Output = Result<Chunks<ChatCompletionChunk>, Error>> + Send {
        client.respond(self, start)
    }

    /// A hash of the tools and the first message, such as an agent's system prompt, with
    /// which every start of the prompt begins: prompts that share a start share it, such
    /// as the turns of a conversation and the conversations of an agent.
    fn session(&self) -> Option<u64> {
        Some(stable_hash(
            &serde_json::to_vec(&(&self.tools, self.messages.first())).ok()?,
        ))
    }

    fn features(&self) -> BTreeSet<Feature> {
        use Feature::*;
        let mut used = BTreeSet::from([Self::ENDPOINT]);
        let mut uses = |feature, condition: bool| {
            if condition {
                used.insert(feature);
            }
        };
        uses(
            StreamUsage,
            self.stream_options.as_ref().and_then(|o| o.include_usage) == Some(true),
        );
        uses(MultipleChoices, self.n.is_some_and(|n| n > 1));
        uses(Stop, self.stop.is_some());
        uses(Seed, self.seed.is_some());
        uses(LogitBias, self.logit_bias.as_ref().is_some_and(|b| !b.is_empty()));
        uses(
            Penalties,
            self.frequency_penalty.is_some() || self.presence_penalty.is_some(),
        );
        uses(Sampling, self.temperature.is_some() || self.top_p.is_some());
        uses(Logprobs, self.logprobs == Some(true) || self.top_logprobs.is_some());
        uses(ReasoningEffort, self.reasoning_effort.is_some());
        uses(Verbosity, self.verbosity.is_some());
        uses(ServiceTier, self.service_tier.is_some());
        uses(Prediction, self.prediction.is_some());
        let all_parts = || self.messages.iter().flat_map(|m| parts(m.content.as_ref()));
        uses(
            PromptCaching,
            self.prompt_cache_key.is_some()
                || self.prompt_cache_retention.is_some()
                || self.prompt_cache_options.is_some()
                || all_parts().any(|part| part.prompt_cache_breakpoint().is_some()),
        );
        uses(EndUserIds, self.user.is_some() || self.safety_identifier.is_some());
        uses(Metadata, self.metadata.is_some());
        uses(Store, self.store == Some(true));
        uses(Moderation, self.moderation.is_some());
        uses(WebSearch, self.web_search_options.is_some());
        uses(
            JsonObject,
            matches!(self.response_format, Some(ResponseFormat::JsonObject { .. })),
        );
        uses(
            JsonSchema,
            matches!(self.response_format, Some(ResponseFormat::JsonSchema { .. })),
        );
        let audio_out = self.modalities.as_ref().is_some_and(|m| m.contains(&Modality::Audio));
        uses(AudioOutput, audio_out || self.audio.is_some());
        uses(Tools, self.tools.as_ref().is_some_and(|t| !t.is_empty()));
        let strict = |tool: &Tool| matches!(tool, Tool::Function { function, .. } if function.strict == Some(true));
        uses(StrictTools, self.tools.iter().flatten().any(strict));
        uses(ToolChoice, self.tool_choice.is_some());
        uses(AllowedTools, allows_tools(self.tool_choice.as_ref()));
        uses(ParallelToolCalls, self.parallel_tool_calls.is_some());
        let called = |m: &Message| m.function_call.is_some() || m.role == Role::Function;
        uses(
            Functions,
            self.functions.is_some() || self.function_call.is_some() || self.messages.iter().any(called),
        );
        uses(Images, all_parts().any(|p| matches!(p, ContentPart::ImageUrl { .. })));
        let remote = |p: &ContentPart| matches!(p, ContentPart::ImageUrl { image_url, .. } if !image_url.url.starts_with("data:"));
        uses(RemoteImages, all_parts().any(remote));
        uses(
            AudioInput,
            all_parts().any(|p| matches!(p, ContentPart::InputAudio { .. })),
        );
        uses(Files, all_parts().any(|p| matches!(p, ContentPart::File { .. })));
        uses(
            ContentParts,
            self.messages
                .iter()
                .any(|m| matches!(m.content, Some(Content::Parts(_)))),
        );
        uses(DeveloperRole, self.messages.iter().any(|m| m.role == Role::Developer));
        uses(MessageNames, self.messages.iter().any(|m| m.name.is_some()));
        uses(MaxCompletionTokens, self.max_completion_tokens.is_some());
        uses(MaxTokens, self.max_tokens.is_some());
        used
    }
}

impl Wire for DecisionRequest {
    const ENDPOINT: Feature = Feature::Decisions;

    /// Decisions, with the images and audio among the parts of the state and the assets.
    fn features(&self) -> BTreeSet<Feature> {
        let media: Vec<_> = self.media().collect();
        let mut used = BTreeSet::from([Self::ENDPOINT]);
        if media.iter().any(|kind| matches!(*kind, "image_url" | "image")) {
            used.insert(Feature::Images);
        }
        if media.contains(&"input_audio") {
            used.insert(Feature::AudioInput);
        }
        used
    }
}

impl Wire for CompletionRequest {
    const ENDPOINT: Feature = Feature::TextCompletions;

    fn features(&self) -> BTreeSet<Feature> {
        use Feature::*;
        let mut used = BTreeSet::from([Self::ENDPOINT]);
        let mut uses = |feature, condition: bool| {
            if condition {
                used.insert(feature);
            }
        };
        uses(
            StreamUsage,
            self.stream_options.as_ref().and_then(|o| o.include_usage) == Some(true),
        );
        uses(MultipleChoices, self.n.is_some_and(|n| n > 1));
        uses(Stop, self.stop.is_some());
        uses(Seed, self.seed.is_some());
        uses(LogitBias, self.logit_bias.as_ref().is_some_and(|b| !b.is_empty()));
        uses(
            Penalties,
            self.frequency_penalty.is_some() || self.presence_penalty.is_some(),
        );
        uses(Sampling, self.temperature.is_some() || self.top_p.is_some());
        uses(Logprobs, self.logprobs.is_some());
        uses(EndUserIds, self.user.is_some());
        uses(Suffix, self.suffix.is_some());
        uses(Echo, self.echo == Some(true));
        uses(BestOf, self.best_of.is_some_and(|b| b > 1));
        used
    }
}

fn parts(content: Option<&Content>) -> impl Iterator<Item = &ContentPart> {
    match content {
        Some(Content::Parts(parts)) => parts.iter(),
        _ => [].iter(),
    }
}

fn allows_tools(choice: Option<&ToolChoice>) -> bool {
    matches!(choice, Some(ToolChoice::Named(NamedToolChoice::AllowedTools { .. })))
}

/// Whether a tool choice makes the model call a tool.
pub(crate) fn forces_a_call(choice: Option<&ToolChoice>) -> bool {
    match choice {
        Some(ToolChoice::Mode(mode)) => *mode == ToolChoiceMode::Required,
        Some(ToolChoice::Named(NamedToolChoice::AllowedTools { allowed_tools, .. })) => {
            allowed_tools.mode == ToolChoiceMode::Required
        }
        Some(ToolChoice::Named(_)) => true,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_configuration() {
        assert_eq!(Feature::MultipleChoices.to_string(), "multiple_choices");
        let parsed: Feature = serde_json::from_str("\"json_schema\"").unwrap();
        assert_eq!(parsed, Feature::JsonSchema);
    }

    #[test]
    fn a_plain_request_uses_only_its_endpoint() {
        let request = ChatRequest::new("m", vec![slopfarm_types::Message::user("hi")]);
        assert_eq!(request.features(), [Feature::ChatCompletions].into());
    }

    #[test]
    fn requests_list_what_they_use() {
        let request: ChatRequest = serde_json::from_value(serde_json::json!({
            "model": "m", "n": 2, "stop": ["x"], "tool_choice": "required", "max_tokens": 5,
            "tools": [{"type": "function", "function": {"name": "f"}}],
            "messages": [
                {"role": "developer", "content": "be nice", "name": "boss"},
                {"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:"}}]}
            ]
        }))
        .unwrap();
        use Feature::*;
        let expected = [
            ChatCompletions,
            MultipleChoices,
            Stop,
            Tools,
            ToolChoice,
            Images,
            ContentParts,
            DeveloperRole,
            MessageNames,
            MaxTokens,
        ];
        assert_eq!(request.features(), expected.into_iter().collect());
        let capabilities = Capabilities::without([Images, Seed]);
        assert_eq!(capabilities.first_missing(request.features()), Some(Images));

        let completion: CompletionRequest =
            serde_json::from_value(serde_json::json!({"model": "m", "prompt": "hi", "max_tokens": 5})).unwrap();
        assert_eq!(completion.features(), [TextCompletions].into_iter().collect());
        let decision = DecisionRequest::default();
        assert_eq!(decision.features(), [Decisions].into());
        let seen: DecisionRequest = serde_json::from_value(serde_json::json!({"model": "m", "questions": {},
            "state": ["What is it?", {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}}]}))
        .unwrap();
        assert_eq!(seen.features(), [Decisions, Images].into());
        let only_decisions = Capabilities::without([ChatCompletions, TextCompletions]);
        assert_eq!(only_decisions.first_missing(request.features()), Some(ChatCompletions));
        assert_eq!(only_decisions.first_missing(decision.features()), None);
    }
}
