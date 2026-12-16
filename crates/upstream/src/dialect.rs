//! The providers slopfarm knows: what each lacks and how each spells the OpenAI API, and
//! the providers that only search the web.
//!
//! A feature counts as lacking when the provider documents it as unsupported or
//! ignored, when its source code shows it (Ollama), when the provider publishes a list
//! of supported parameters without it, or when a live request shows it. Sources are in
//! `docs/providers.md`.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use slopfarm_types::{ChatRequest, Message, ReasoningEffort, ResponseFormat, Role, ToolCall};

use crate::features::forces_a_call;
use crate::{Capabilities, Feature, Uncensored};

/// How a provider speaks: the OpenAI API for its models, and its own API for web search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dialect {
    /// An OpenAI-compatible API without known quirks; it is assumed to support
    /// everything but `allowed_tools`, which the gateway emulates.
    Generic,
    OpenAi,
    /// Azure OpenAI; the key goes in an `api-key` header.
    Azure,
    /// Anthropic's OpenAI SDK compatibility layer.
    Anthropic,
    /// Google's Gemini OpenAI compatibility layer.
    Gemini,
    Mistral,
    Groq,
    DeepSeek,
    XAi,
    Cerebras,
    Together,
    Fireworks,
    /// Perplexity's Sonar API.
    Perplexity,
    /// Cohere's compatibility API.
    Cohere,
    /// MiniMax's OpenAI-compatible API.
    MiniMax,
    /// OpenCode's Console: Zen, paid as you go, and the Go subscription.
    OpenCode,
    /// Ablitron's abliterated models.
    Ablitron,
    /// Entrim's open models, some of them abliterated.
    Entrim,
    /// OpenLux, a relay that bills by use and runs a fork of new-api.
    OpenLux,
    /// The backend of OpenAI's Codex, which serves a ChatGPT plan to an account signed in
    /// by device code, and speaks only the Responses API.
    Codex,
    OpenRouter,
    Requesty,
    /// Vercel's AI Gateway.
    Vercel,
    /// Cloudflare's AI Gateway and Workers AI.
    Cloudflare,
    Portkey,
    Ollama,
    Vllm,
    /// llama.cpp's `llama-server`.
    LlamaCpp,
    LmStudio,
    LocalAi,
    SgLang,
    /// Hugging Face Text Generation Inference.
    Tgi,
    KoboldCpp,
    /// mistral.rs, which is not Mistral's API.
    MistralRs,
    /// Exa's web search, without models.
    Exa,
    /// Tavily's web search, without models.
    Tavily,
    /// Firecrawl's web search, without models.
    Firecrawl,
}

/// The name in configuration files, such as `openrouter`.
impl std::fmt::Display for Dialect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        crate::serde_name(self, f)
    }
}

impl Dialect {
    /// The dialect of a provider by its base URL; [`Dialect::Generic`] if it is unknown.
    pub fn detect(base_url: &str) -> Self {
        let Ok(uri) = base_url.parse::<http::Uri>() else {
            return Self::Generic;
        };
        let host = uri.host().unwrap_or_default().to_ascii_lowercase();
        let on = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
        match () {
            _ if on("api.openai.com") => Self::OpenAi,
            _ if on("openai.azure.com") || on("cognitiveservices.azure.com") || on("services.ai.azure.com") => {
                Self::Azure
            }
            _ if on("api.anthropic.com") => Self::Anthropic,
            _ if on("generativelanguage.googleapis.com") => Self::Gemini,
            _ if on("api.mistral.ai") => Self::Mistral,
            _ if on("api.groq.com") => Self::Groq,
            _ if on("api.deepseek.com") => Self::DeepSeek,
            _ if on("api.x.ai") => Self::XAi,
            _ if on("api.cerebras.ai") => Self::Cerebras,
            _ if on("api.together.xyz") || on("api.together.ai") => Self::Together,
            _ if on("api.fireworks.ai") => Self::Fireworks,
            _ if on("api.perplexity.ai") => Self::Perplexity,
            _ if on("api.cohere.ai") || on("api.cohere.com") => Self::Cohere,
            _ if on("api.minimax.io") || on("api.minimaxi.com") => Self::MiniMax,
            _ if on("opencode.ai") => Self::OpenCode,
            _ if on("ablitron.com") => Self::Ablitron,
            _ if on("entrim.ai") => Self::Entrim,
            _ if on("openlux.ai") => Self::OpenLux,
            _ if on("chatgpt.com") && uri.path().starts_with("/backend-api/codex") => Self::Codex,
            _ if on("openrouter.ai") => Self::OpenRouter,
            _ if on("router.requesty.ai") || on("router.eu.requesty.ai") => Self::Requesty,
            _ if on("ai-gateway.vercel.sh") => Self::Vercel,
            _ if on("gateway.ai.cloudflare.com") || (on("api.cloudflare.com") && uri.path().contains("/ai/")) => {
                Self::Cloudflare
            }
            _ if on("api.portkey.ai") => Self::Portkey,
            _ if on("api.exa.ai") => Self::Exa,
            _ if on("api.tavily.com") => Self::Tavily,
            _ if on("api.firecrawl.dev") => Self::Firecrawl,
            _ if uri.port_u16() == Some(11434) => Self::Ollama,
            _ if uri.port_u16() == Some(1234) => Self::LmStudio,
            _ if uri.port_u16() == Some(30000) => Self::SgLang,
            _ if uri.port_u16() == Some(5001) => Self::KoboldCpp,
            _ => Self::Generic,
        }
    }

    /// What the provider supports.
    pub fn capabilities(self) -> Capabilities {
        use Feature::*;
        let lacks: &[Feature] = match self {
            Self::Generic => &[],
            // OpenAI's reasoning models reject `max_tokens`; all models take `max_completion_tokens`.
            // OpenAI's decisions take its own shape, at `/decisions`; on Azure, Foundry's take
            // System One's.
            Self::OpenAi => &[MaxTokens, Decisions],
            Self::Azure => &[MaxTokens],
            Self::Anthropic => &[
                MultipleChoices,
                Logprobs,
                LogitBias,
                Seed,
                Penalties,
                ReasoningEffort,
                Verbosity,
                ServiceTier,
                PromptCaching,
                EndUserIds,
                Metadata,
                Prediction,
                AudioOutput,
                AudioInput,
                Files,
                JsonObject,
                StrictTools,
                WebSearch,
                MessageNames,
            ],
            Self::Mistral => &[
                LogitBias,
                EndUserIds,
                MaxCompletionTokens,
                StreamUsage,
                DeveloperRole,
                AudioOutput,
                WebSearch,
            ],
            Self::Groq => &[
                MultipleChoices,
                Logprobs,
                LogitBias,
                MessageNames,
                AudioOutput,
                StructuredStreaming,
            ],
            Self::DeepSeek => &[
                MultipleChoices,
                LogitBias,
                Penalties,
                Seed,
                JsonSchema,
                MaxCompletionTokens,
                AudioInput,
                AudioOutput,
                ServiceTier,
                Verbosity,
                Metadata,
                Prediction,
                PromptCaching,
                WebSearch,
                ParallelToolCalls,
                Functions,
            ],
            Self::XAi => &[
                Penalties,
                Stop,
                Logprobs,
                LogitBias,
                MaxTokens,
                AudioOutput,
                Verbosity,
                Metadata,
                Prediction,
            ],
            Self::Cerebras => &[
                MultipleChoices,
                RemoteImages,
                AudioInput,
                Files,
                AudioOutput,
                WebSearch,
                Verbosity,
                Metadata,
                StreamUsage,
                StructuredStreaming,
            ],
            Self::Together => &[LogitBias, Logprobs, ServiceTier, Metadata, Prediction, AudioOutput],
            Self::Perplexity => &[
                MultipleChoices,
                Seed,
                Logprobs,
                LogitBias,
                Penalties,
                Tools,
                ToolChoice,
                ParallelToolCalls,
                Functions,
                EndUserIds,
                MaxCompletionTokens,
                StreamUsage,
                AudioOutput,
                AudioInput,
                ServiceTier,
                Verbosity,
                Metadata,
                Prediction,
                PromptCaching,
                // It takes decisions in System One's shape at `/v1/decisions`.
                Decisions,
            ],
            Self::Cohere => &[
                MultipleChoices,
                Logprobs,
                LogitBias,
                ParallelToolCalls,
                ToolChoice,
                MaxCompletionTokens,
                StreamUsage,
                EndUserIds,
                ServiceTier,
                Metadata,
                Prediction,
                AudioOutput,
                Verbosity,
                PromptCaching,
                WebSearch,
                Functions,
            ],
            // MiniMax lists the parameters it takes; of the others it ignores some, such
            // as `stop` and `tool_choice`, and rejects others, such as `n` above 1.
            Self::MiniMax => &[
                MultipleChoices,
                Stop,
                Seed,
                LogitBias,
                Penalties,
                Sampling,
                Logprobs,
                Verbosity,
                Prediction,
                PromptCaching,
                EndUserIds,
                Metadata,
                WebSearch,
                JsonObject,
                JsonSchema,
                StrictTools,
                ToolChoice,
                ParallelToolCalls,
                Functions,
                AudioInput,
                AudioOutput,
                Files,
                // Seen live on 2026-12-12: `/systemone` is not found.
                Decisions,
            ],
            Self::Vercel => &[
                MultipleChoices,
                Seed,
                Logprobs,
                LogitBias,
                ParallelToolCalls,
                StreamUsage,
                ServiceTier,
                Verbosity,
                Metadata,
                Prediction,
                PromptCaching,
                Functions,
                AudioInput,
                AudioOutput,
                WebSearch,
            ],
            Self::LmStudio => &[
                MultipleChoices,
                Logprobs,
                MaxCompletionTokens,
                ToolChoice,
                ParallelToolCalls,
                ReasoningEffort,
                JsonObject,
                EndUserIds,
                ServiceTier,
                Verbosity,
                Metadata,
                Prediction,
                PromptCaching,
                StreamUsage,
                WebSearch,
                Functions,
                AudioInput,
                AudioOutput,
                Files,
            ],
            Self::LocalAi => &[ParallelToolCalls, AudioOutput],
            // Ollama ignores fields it does not know, so everything it lacks fails silently.
            Self::Ollama => &[
                MultipleChoices,
                LogitBias,
                ToolChoice,
                ParallelToolCalls,
                MaxCompletionTokens,
                Functions,
                RemoteImages,
                Files,
                DeveloperRole,
                EndUserIds,
                AudioOutput,
                WebSearch,
                ServiceTier,
                Verbosity,
                Metadata,
                Prediction,
                PromptCaching,
            ],
            Self::Fireworks => &[Verbosity, WebSearch, AudioOutput, AudioInput, Files],
            // Seen live: `n` above 1 is rejected, `/completions` and `/systemone` are not
            // found, and `web_search_options` is ignored or rejected. What else a model
            // lacks, the model list says model by model.
            Self::OpenCode => &[MultipleChoices, WebSearch, TextCompletions, Decisions],
            // Seen live on 2026-12-06: `n` above 1, `functions`, `prompt_cache_retention`,
            // `web_search_options`, audio and file parts get 400, image URLs 502; stop
            // sequences also cut the reasoning; `seed`, `logprobs` and message names are
            // ignored; `tool_choice: "none"` swallows the answer and Ablitron Pro ignores
            // forced calls; `/completions` and `/systemone` are not found.
            Self::Ablitron => &[
                MultipleChoices,
                Stop,
                Seed,
                Logprobs,
                PromptCaching,
                ToolChoice,
                Functions,
                AudioOutput,
                AudioInput,
                Files,
                WebSearch,
                RemoteImages,
                MessageNames,
                TextCompletions,
                Decisions,
            ],
            // Seen live on 2026-12-15: `n` above 1, `functions` and audio parts get 400;
            // stop sequences also cut the reasoning; `seed` does not repeat answers;
            // message names, `web_search_options`, audio answers and `suffix` are ignored;
            // an image URL on Wikimedia, which slopfarm fetches, did not load; `/systemone`
            // is not found.
            Self::Entrim => &[
                MultipleChoices,
                Stop,
                Seed,
                Functions,
                AudioInput,
                AudioOutput,
                WebSearch,
                MessageNames,
                RemoteImages,
                Suffix,
                Decisions,
            ],
            // Its list of parameters lacks the rest; seen live, the groups that resell
            // Codex ignore `n`, `stop` and `logprobs`, `/completions` fails, and its model
            // list names no endpoint for decisions.
            Self::OpenLux => &[
                MultipleChoices,
                Stop,
                Logprobs,
                TextCompletions,
                Prediction,
                Metadata,
                ServiceTier,
                AudioOutput,
                Verbosity,
                PromptCaching,
                Functions,
                Decisions,
            ],
            // Seen live on 2026-12-16: `temperature` and `top_p` get 400; on 2026-12-17
            // `prompt_cache_retention`, `prompt_cache_options` and cache breakpoints, so
            // Codex lacks prompt caching, and slopfarm sends the session as its key. The
            // Responses API has no stop sequences, choices, seeds, penalties, logit biases,
            // message names, predicted outputs or `max_tokens`. slopfarm translates what
            // Codex itself sends: streams, with images inline, without the faster tiers that
            // use more of the plan and without web search. The rest counts as lacking.
            Self::Codex => &[
                WholeAnswers,
                MultipleChoices,
                Stop,
                Seed,
                LogitBias,
                Penalties,
                Sampling,
                Logprobs,
                Prediction,
                PromptCaching,
                EndUserIds,
                Metadata,
                ServiceTier,
                WebSearch,
                JsonObject,
                AudioOutput,
                AudioInput,
                Files,
                RemoteImages,
                Functions,
                MessageNames,
                MaxTokens,
                TextCompletions,
                Decisions,
            ],
            // OpenRouter passes parameters it does not list to providers that may ignore them.
            // Some of its models have no endpoint that fetches image URLs.
            Self::OpenRouter => &[
                MultipleChoices,
                ServiceTier,
                Prediction,
                Metadata,
                AudioOutput,
                RemoteImages,
            ],
            // vLLM ignores `user`.
            Self::Vllm => &[EndUserIds, AudioOutput],
            Self::LlamaCpp | Self::SgLang | Self::Tgi => &[AudioOutput],
            // Seen live: one choice whatever `n` is, and no call for a required one.
            Self::KoboldCpp => &[MultipleChoices, ToolChoice, AudioOutput],
            // Seen live: `n` above 1 fails, a required tool choice calls tools until the
            // token limit, and content parts fail, which cache breakpoints need; the rest
            // as documented.
            Self::MistralRs => &[
                MultipleChoices,
                ToolChoice,
                JsonObject,
                EndUserIds,
                Metadata,
                ServiceTier,
                ParallelToolCalls,
                PromptCaching,
            ],
            // Google's decisions take a shape of their own, and Workers AI runs decision
            // models at a path of its own.
            Self::Gemini | Self::Cloudflare => &[Decisions],
            Self::Requesty | Self::Portkey => &[],
            // They serve no models, so nothing reaches them that could lack anything.
            Self::Exa | Self::Tavily | Self::Firecrawl => &[],
        };
        // Stored completions and moderation exist only on the OpenAI platform, and only
        // OpenAI and Fireworks document allowed tools, which the gateway emulates exactly.
        let platform: &[Feature] = match self {
            Self::OpenAi | Self::Azure => &[],
            Self::Generic => &[AllowedTools],
            Self::Fireworks => &[Store, Moderation],
            _ => &[Store, Moderation, AllowedTools],
        };
        Capabilities::without(lacks.iter().chain(platform).copied())
    }

    /// The path of the model list. OpenRouter lists only the models that answer with text
    /// unless asked for others too, such as decision models.
    pub(crate) fn models_path(self) -> &'static str {
        match self {
            Self::OpenRouter => "/models?output_modalities=text,decisions",
            // Codex lists the models that a client of its version may use.
            Self::Codex => "/models?client_version=0.178.0",
            _ => "/models",
        }
    }

    /// Whether the provider's key is a sign-in to an account, which slopfarm refreshes:
    /// Codex's.
    pub fn signs_in(self) -> bool {
        matches!(self, Self::Codex)
    }

    /// Whether the provider serves models; those that only search the web serve none.
    pub fn serves_models(self) -> bool {
        !matches!(self, Self::Exa | Self::Tavily | Self::Firecrawl)
    }

    /// What all of the provider's models answer that most models refuse: Ablitron's are
    /// abliterated.
    pub fn uncensored(self) -> BTreeSet<Uncensored> {
        match self {
            Self::Ablitron => Uncensored::ALL.into(),
            _ => BTreeSet::new(),
        }
    }

    /// Whether answers report what they cost, as `usage.cost`.
    pub fn reports_costs(self) -> bool {
        matches!(self, Self::OpenRouter | Self::Requesty | Self::OpenCode)
    }

    /// Whether the provider publishes the prices of the models a key may use, which the
    /// client fetches with [`Client::prices`](crate::Client::prices).
    pub fn publishes_prices(self) -> bool {
        matches!(self, Self::OpenLux)
    }

    /// The name under which the provider prices a model: for OpenLux, the name without
    /// a suffix that only sets how it picks a group, such as `:floor`.
    pub fn priced_as(self, model: &str) -> &str {
        const PRIORITIES: [&str; 6] = [":price", ":floor", ":speed", ":nitro", ":success_rate", ":stable"];
        match self {
            Self::OpenLux => (PRIORITIES.iter())
                .find_map(|suffix| model.strip_suffix(suffix))
                .unwrap_or(model),
            _ => model,
        }
    }

    /// The header that names the session of a request, for providers that keep the
    /// requests of a session on the machine that has their prompt cache, as their docs or
    /// their own clients say (docs/providers.md).
    pub(crate) fn session_header(self) -> Option<http::HeaderName> {
        let name = match self {
            Self::OpenCode => "x-opencode-session",
            Self::OpenRouter | Self::Vercel | Self::Vllm => "x-session-id",
            Self::Fireworks | Self::Cloudflare => "x-session-affinity",
            Self::XAi => "x-grok-conv-id",
            Self::Codex => "session-id",
            _ => return None,
        };
        Some(http::HeaderName::from_static(name))
    }

    /// The header that carries the API key, and whether the key needs a `Bearer` prefix.
    pub(crate) fn auth_header(self) -> (http::HeaderName, bool) {
        match self {
            Self::Azure => (http::HeaderName::from_static("api-key"), false),
            _ => (http::header::AUTHORIZATION, true),
        }
    }

    /// A chat request as the dialect spells it, if that differs.
    pub(crate) fn spell_chat(self, request: &ChatRequest) -> Option<ChatRequest> {
        // Defaults that some providers reject when they are spelled out.
        let text_format = matches!(request.response_format, Some(ResponseFormat::Text { .. }));
        let no_tools = request.tools.as_ref().is_some_and(Vec::is_empty);
        let spell: fn(&mut ChatRequest) = match self {
            Self::Anthropic => spell_anthropic,
            Self::Mistral => spell_mistral,
            Self::DeepSeek => spell_deepseek,
            Self::Cohere => spell_cohere,
            Self::Vercel => spell_vercel,
            Self::Cerebras => one_limit,
            Self::Fireworks => spell_fireworks,
            Self::MiniMax => spell_minimax,
            Self::Ablitron => spell_ablitron,
            Self::OpenLux => end_user_as_user,
            // Seen live: text models fail on content parts, even text ones.
            Self::MistralRs => |request| request.messages.iter_mut().for_each(Message::flatten_text),
            _ if text_format || no_tools => |_| {},
            _ => return None,
        };
        let mut request = request.clone();
        if text_format {
            request.response_format = None;
        }
        if no_tools {
            // A choice among no tools means nothing; OpenAI rejects it.
            (request.tools, request.tool_choice, request.parallel_tool_calls) = (None, None, None);
        }
        spell(&mut request);
        Some(request)
    }
}

/// Anthropic takes only strict JSON schemas; a strict schema gives what a loose one asks for.
fn spell_anthropic(request: &mut ChatRequest) {
    if let Some(ResponseFormat::JsonSchema { json_schema, .. }) = &mut request.response_format {
        json_schema.strict = Some(true);
    }
}

/// Mistral takes `random_seed`, tool call IDs of nine letters and digits, `name` only
/// on tool messages, and only the message fields it knows.
fn spell_mistral(request: &mut ChatRequest) {
    if let Some(seed) = request.seed.take() {
        request.extra.insert("random_seed".into(), seed.into());
    }
    for message in &mut request.messages {
        if message.role != Role::Tool {
            message.name = None;
        }
        message
            .extra
            .retain(|key, _| message.role == Role::Assistant && key == "prefix");
        if let Some(id) = &mut message.tool_call_id {
            *id = mistral_id(id);
        }
        for call in message.tool_calls.iter_mut().flatten() {
            match call {
                ToolCall::Function { id, .. } | ToolCall::Custom { id, .. } => *id = mistral_id(id),
                ToolCall::Other(_) => {}
            }
        }
    }
}

/// A tool call ID that Mistral accepts: the ID itself if it is nine letters and digits,
/// else nine characters derived from it, the same for the same ID.
fn mistral_id(id: &str) -> String {
    if id.len() == 9 && id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return id.to_owned();
    }
    const DIGITS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut hash = stable_hash(id.as_bytes());
    (0..9)
        .map(|_| {
            let digit = DIGITS[(hash % 62) as usize];
            hash /= 62;
            char::from(digit)
        })
        .collect()
}

/// FNV-1a, which gives the same hash in every process and version.
pub(crate) fn stable_hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// DeepSeek takes the end user as `user_id`, text only as strings, and, in requests with
/// tools, the reasoning of every earlier assistant message.
fn spell_deepseek(request: &mut ChatRequest) {
    end_user_as_user(request);
    if let Some(user) = request.user.take() {
        request.extra.insert("user_id".into(), user.into());
    }
    // DeepSeek rejects a forced tool call while it thinks, which it does unless told not to.
    if forces_a_call(request.tool_choice.as_ref()) {
        without_thinking(request);
    }
    let tools = request.tools.as_ref().is_some_and(|tools| !tools.is_empty());
    for message in &mut request.messages {
        message.flatten_text();
        if message.role != Role::Assistant {
            continue;
        }
        if !message.extra.contains_key("reasoning_content")
            && let Some(reasoning) = message.extra.get("reasoning").cloned()
        {
            message.extra.insert("reasoning_content".into(), reasoning);
        }
        if tools && !message.extra.contains_key("reasoning_content") {
            // The least the API accepts when the consumer dropped the reasoning.
            message.extra.insert("reasoning_content".into(), " ".into());
        }
    }
}

/// MiniMax leaves the thinking of older models in the content, between `<think>`
/// tags, unless asked to split it off, as newer models always do. It takes a
/// `reasoning_effort` from `low` to `max`, and turns thinking off with `thinking`,
/// which its newer models refuse.
fn spell_minimax(request: &mut ChatRequest) {
    request.extra.entry("reasoning_split").or_insert(true.into());
    match request.reasoning_effort {
        Some(ReasoningEffort::None) => without_thinking(request),
        Some(ReasoningEffort::Minimal) => request.reasoning_effort = Some(ReasoningEffort::Low),
        _ => {}
    }
}

/// Turns thinking off the way DeepSeek and MiniMax take it.
fn without_thinking(request: &mut ChatRequest) {
    request.reasoning_effort = None;
    (request.extra).insert("thinking".into(), serde_json::json!({"type": "disabled"}));
}

/// The most output tokens Ablitron allows.
const ABLITRON_OUTPUT: u32 = 16_384;

/// Ablitron takes one output limit of at most 16,384 tokens, and stops at 2,048 without
/// one, often within the reasoning. It gets the lower of the two limits, at most 16,384,
/// and 16,384 without one.
fn spell_ablitron(request: &mut ChatRequest) {
    let limit = (request.max_tokens.take().into_iter())
        .chain(request.max_completion_tokens.take())
        .min();
    request.max_completion_tokens = Some(limit.unwrap_or(ABLITRON_OUTPUT).min(ABLITRON_OUTPUT));
}

/// Vercel takes the end user as `safety_identifier`, OpenAI's successor of `user`.
fn spell_vercel(request: &mut ChatRequest) {
    if let Some(user) = request.user.take() {
        request.safety_identifier.get_or_insert(user);
    }
}

/// Fireworks takes the end user as `user`, and the token limit once.
fn spell_fireworks(request: &mut ChatRequest) {
    end_user_as_user(request);
    one_limit(request);
}

/// The end user as `user`, for providers that do not take `safety_identifier`.
fn end_user_as_user(request: &mut ChatRequest) {
    if let Some(id) = request.safety_identifier.take() {
        request.user.get_or_insert(id);
    }
}

/// The lower of two token limits as `max_completion_tokens`, for providers that take
/// `max_tokens` as its alias and reject both at once.
fn one_limit(request: &mut ChatRequest) {
    if let (Some(old), Some(new)) = (request.max_tokens, request.max_completion_tokens) {
        request.max_tokens = None;
        request.max_completion_tokens = Some(old.min(new));
    }
}

/// Cohere turns reasoning only on (`high`) or off (`none`).
fn spell_cohere(request: &mut ChatRequest) {
    if let Some(effort) = &mut request.reasoning_effort
        && !matches!(effort, ReasoningEffort::None | ReasoningEffort::High)
    {
        *effort = ReasoningEffort::High;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn providers_are_detected_by_host() {
        let cases = [
            ("https://api.openai.com/v1", Dialect::OpenAi),
            ("https://my-resource.openai.azure.com/openai/v1", Dialect::Azure),
            ("https://api.anthropic.com/v1/", Dialect::Anthropic),
            (
                "https://generativelanguage.googleapis.com/v1beta/openai/",
                Dialect::Gemini,
            ),
            ("https://api.mistral.ai/v1", Dialect::Mistral),
            ("https://api.groq.com/openai/v1", Dialect::Groq),
            ("https://api.deepseek.com", Dialect::DeepSeek),
            ("https://api.cohere.ai/compatibility/v1", Dialect::Cohere),
            ("https://api.minimax.io/v1", Dialect::MiniMax),
            ("https://api.minimaxi.com/v1", Dialect::MiniMax),
            ("https://opencode.ai/inference/go/openai/v1", Dialect::OpenCode),
            ("https://ablitron.com/v1", Dialect::Ablitron),
            ("https://api.entrim.ai/v1", Dialect::Entrim),
            ("https://api.openlux.ai/v1", Dialect::OpenLux),
            ("https://openrouter.ai/api/v1", Dialect::OpenRouter),
            ("https://router.eu.requesty.ai/v1", Dialect::Requesty),
            ("https://ai-gateway.vercel.sh/v1", Dialect::Vercel),
            (
                "https://gateway.ai.cloudflare.com/v1/acc/gw/compat",
                Dialect::Cloudflare,
            ),
            (
                "https://api.cloudflare.com/client/v4/accounts/acc/ai/v1",
                Dialect::Cloudflare,
            ),
            ("https://api.portkey.ai/v1", Dialect::Portkey),
            ("https://api.exa.ai", Dialect::Exa),
            ("https://api.tavily.com", Dialect::Tavily),
            ("https://api.firecrawl.dev/v2", Dialect::Firecrawl),
            ("http://127.0.0.1:11434/v1", Dialect::Ollama),
            ("http://localhost:1234/v1", Dialect::LmStudio),
            ("http://127.0.0.1:30000/v1", Dialect::SgLang),
            ("http://localhost:5001/v1", Dialect::KoboldCpp),
            ("http://gpu-box:8000/v1", Dialect::Generic),
        ];
        for (url, dialect) in cases {
            assert_eq!(Dialect::detect(url), dialect, "{url}");
        }
        for name in [
            "llamacpp",
            "lmstudio",
            "localai",
            "sglang",
            "tgi",
            "requesty",
            "koboldcpp",
            "mistralrs",
            "minimax",
            "opencode",
            "ablitron",
            "entrim",
            "openlux",
        ] {
            let parsed: Dialect = serde_json::from_value(json!(name)).unwrap();
            assert_eq!(parsed.to_string(), name);
        }
    }

    #[test]
    fn mistral_spelling() {
        let request: ChatRequest = serde_json::from_value(json!({
            "model": "m", "seed": 7, "tool_choice": "required",
            "messages": [
                {"role": "user", "name": "alice", "content": "hi"},
                {"role": "assistant", "content": null, "reasoning_content": "hmm", "prefix": false,
                 "tool_calls": [{"id": "call_abcdefghijklmnop", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
                {"role": "tool", "name": "f", "tool_call_id": "call_abcdefghijklmnop", "content": "ok"},
                {"role": "assistant", "content": "x", "tool_calls": [{"id": "Abc123xyz", "type": "function", "function": {"name": "f", "arguments": "{}"}}]}
            ]
        }))
        .unwrap();
        let spelled = serde_json::to_value(Dialect::Mistral.spell_chat(&request).unwrap()).unwrap();
        assert_eq!(spelled["random_seed"], 7);
        assert!(spelled.get("seed").is_none());
        assert_eq!(spelled["tool_choice"], "required", "Mistral documents `required`");
        assert!(spelled["messages"][0].get("name").is_none());
        assert!(spelled["messages"][1].get("reasoning_content").is_none());
        assert_eq!(spelled["messages"][1]["prefix"], false);
        let id = spelled["messages"][1]["tool_calls"][0]["id"].as_str().unwrap();
        assert!(id.len() == 9 && id.bytes().all(|b| b.is_ascii_alphanumeric()), "{id}");
        assert_eq!(
            spelled["messages"][2]["tool_call_id"], id,
            "the answer keeps pointing at its call"
        );
        assert_eq!(spelled["messages"][2]["name"], "f");
        assert_eq!(
            spelled["messages"][3]["tool_calls"][0]["id"], "Abc123xyz",
            "valid IDs stay"
        );
    }

    #[test]
    fn deepseek_spelling() {
        let request: ChatRequest = serde_json::from_value(json!({
            "model": "deepseek-v4-pro", "user": "u1",
            "tools": [{"type": "function", "function": {"name": "f"}}],
            "messages": [
                {"role": "system", "content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]},
                {"role": "assistant", "content": "x", "reasoning": "thought"},
                {"role": "assistant", "content": "y"}
            ]
        }))
        .unwrap();
        let spelled = serde_json::to_value(Dialect::DeepSeek.spell_chat(&request).unwrap()).unwrap();
        assert_eq!(spelled["user_id"], "u1");
        assert!(spelled.get("user").is_none());
        assert_eq!(spelled["messages"][0]["content"], "ab");
        assert_eq!(spelled["messages"][1]["reasoning_content"], "thought");
        assert_eq!(
            spelled["messages"][2]["reasoning_content"], " ",
            "with tools, every turn needs it"
        );

        let mut without_tools = request;
        without_tools.tools = None;
        let spelled = serde_json::to_value(Dialect::DeepSeek.spell_chat(&without_tools).unwrap()).unwrap();
        assert!(spelled["messages"][2].get("reasoning_content").is_none());
    }

    #[test]
    fn cohere_reasoning_is_on_or_off() {
        let mut request = ChatRequest::new("m", vec![Message::user("hi")]);
        request.reasoning_effort = Some(ReasoningEffort::Medium);
        let spelled = Dialect::Cohere.spell_chat(&request).unwrap();
        assert_eq!(spelled.reasoning_effort, Some(ReasoningEffort::High));
    }

    #[test]
    fn minimax_spelling() {
        let request = ChatRequest::new("MiniMax-M3", vec![Message::user("hi")]);
        let spelled = Dialect::MiniMax.spell_chat(&request).unwrap();
        assert_eq!(
            spelled.extra["reasoning_split"], true,
            "thinking apart from the content"
        );
        let mut inline = request.clone();
        inline.extra.insert("reasoning_split".into(), false.into());
        let spelled = Dialect::MiniMax.spell_chat(&inline).unwrap();
        assert_eq!(spelled.extra["reasoning_split"], false);

        let effort = |effort| {
            let mut request = request.clone();
            request.reasoning_effort = Some(effort);
            Dialect::MiniMax.spell_chat(&request).unwrap()
        };
        let off = effort(ReasoningEffort::None);
        assert_eq!(
            (off.reasoning_effort, &off.extra["thinking"]),
            (None, &json!({"type": "disabled"}))
        );
        assert_eq!(
            effort(ReasoningEffort::Minimal).reasoning_effort,
            Some(ReasoningEffort::Low)
        );
        assert_eq!(
            effort(ReasoningEffort::Max).reasoning_effort,
            Some(ReasoningEffort::Max)
        );
    }

    #[test]
    fn an_empty_tool_list_goes_with_its_choice() {
        let request: ChatRequest = serde_json::from_value(json!({"model": "m", "messages": [],
            "tools": [], "tool_choice": "auto", "parallel_tool_calls": true}))
        .unwrap();
        let spelled = serde_json::to_value(Dialect::OpenAi.spell_chat(&request).unwrap()).unwrap();
        assert_eq!(spelled, json!({"model": "m", "messages": []}));
    }

    #[test]
    fn ablitron_gets_one_output_limit() {
        let limit = |max_tokens, max_completion_tokens| {
            let mut request = ChatRequest::new("ablitron-pro", vec![Message::user("hi")]);
            (request.max_tokens, request.max_completion_tokens) = (max_tokens, max_completion_tokens);
            let spelled = Dialect::Ablitron.spell_chat(&request).unwrap();
            assert_eq!(spelled.max_tokens, None);
            spelled.max_completion_tokens
        };
        assert_eq!(limit(Some(500), Some(300)), Some(300), "the lower one");
        assert_eq!(limit(Some(500), None), Some(500));
        assert_eq!(limit(None, Some(32_000)), Some(16_384), "at most 16,384");
        assert_eq!(limit(None, None), Some(16_384), "not Ablitron's 2,048");
        assert!(
            Dialect::Ablitron.capabilities().supports(Feature::WholeAnswers),
            "whole answers time out only after 170 s"
        );
    }

    #[test]
    fn spelled_out_defaults_go() {
        let request = ChatRequest::new("m", vec![Message::user("hi")]);
        assert!(
            Dialect::OpenAi.spell_chat(&request).is_none(),
            "plain requests are not copied"
        );
        let mut defaults = request;
        (defaults.response_format, defaults.tools) = (
            Some(ResponseFormat::Text {
                extra: Default::default(),
            }),
            Some(Vec::new()),
        );
        let spelled = Dialect::Ollama.spell_chat(&defaults).unwrap();
        assert!(spelled.response_format.is_none() && spelled.tools.is_none());
        let tools: ChatRequest = serde_json::from_value(json!({
            "model": "sonar", "messages": [],
            "tools": [{"type": "function", "function": {"name": "f"}}]
        }))
        .unwrap();
        assert!(
            Dialect::Perplexity.spell_chat(&tools).is_none(),
            "tools that `supports` allows reach Perplexity"
        );
    }

    #[test]
    fn only_openai_has_its_platform_features() {
        for dialect in [Dialect::Gemini, Dialect::OpenRouter, Dialect::Vllm] {
            assert!(!dialect.capabilities().supports(Feature::Store), "{dialect}");
        }
        assert!(Dialect::OpenAi.capabilities().supports(Feature::Store));
        assert!(
            Dialect::Mistral.capabilities().supports(Feature::MultipleChoices),
            "Mistral documents n"
        );
    }

    #[test]
    fn only_routers_report_costs() {
        assert!(Dialect::OpenRouter.reports_costs() && Dialect::Requesty.reports_costs());
        assert!(Dialect::OpenCode.reports_costs());
        assert!(!Dialect::MiniMax.reports_costs() && !Dialect::OpenAi.reports_costs());
        assert!(
            !Dialect::OpenLux.reports_costs() && Dialect::OpenLux.publishes_prices(),
            "OpenLux's answers carry no cost; its price list does"
        );
        assert!(!Dialect::OpenRouter.publishes_prices());
    }

    #[test]
    fn openlux_prices_a_model_without_its_priority() {
        assert_eq!(Dialect::OpenLux.priced_as("gpt-6.1-terra:floor"), "gpt-6.1-terra");
        assert_eq!(
            Dialect::OpenLux.priced_as("gpt-6.1-terra:success_rate"),
            "gpt-6.1-terra"
        );
        assert_eq!(Dialect::OpenLux.priced_as("gpt-6.1-terra"), "gpt-6.1-terra");
        assert_eq!(
            Dialect::OpenRouter.priced_as("x/y:floor"),
            "x/y:floor",
            "a model of its own elsewhere"
        );
        let mut request = ChatRequest::new("m", vec![Message::user("hi")]);
        request.safety_identifier = Some("u1".into());
        let spelled = Dialect::OpenLux.spell_chat(&request).unwrap();
        assert_eq!(
            (spelled.user.as_deref(), spelled.safety_identifier),
            (Some("u1"), None),
            "its list has `user` only"
        );
    }
}
