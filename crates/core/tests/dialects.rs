//! Every dialect behind the gateway, in front of a mock of its provider that enforces
//! what the provider's own documentation says it rejects or silently ignores (sources
//! in `docs/providers.md`). The rules are written from the documentation, apart from
//! the dialect tables, so a passing test shows that no request made from the whole chat
//! completions API reaches a provider in a form its documentation rules out, and that the consumer gets
//! a complete answer or a clear `unsupported_feature` refusal.

mod common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};

use common::{Setup, chunk, chunks, serve, serve_images, sse, temp_dir, text};

/// Why a provider's documentation rules out a request, if it does.
type Rules = fn(&Value) -> Option<&'static str>;

/// The first reason that holds.
fn first<const N: usize>(checks: [(bool, &'static str); N]) -> Option<&'static str> {
    checks.into_iter().find_map(|(broken, reason)| broken.then_some(reason))
}

fn has(body: &Value, keys: &[&str]) -> bool {
    keys.iter().any(|key| body.get(*key).is_some_and(|v| !v.is_null()))
}

/// A parameter outside the provider's list of supported ones.
fn unlisted(body: &Value, listed: &[&str]) -> bool {
    body.as_object()
        .unwrap()
        .keys()
        .any(|key| !listed.contains(&key.as_str()))
}

fn messages(body: &Value) -> Vec<Value> {
    body["messages"].as_array().cloned().unwrap_or_default()
}

fn parts(body: &Value) -> Vec<Value> {
    messages(body)
        .iter()
        .filter_map(|m| m["content"].as_array().cloned())
        .flatten()
        .collect()
}

fn part_types(body: &Value) -> Vec<String> {
    parts(body)
        .iter()
        .filter_map(|p| p["type"].as_str().map(str::to_owned))
        .collect()
}

fn remote_images(body: &Value) -> bool {
    parts(body)
        .iter()
        .filter_map(|p| p["image_url"]["url"].as_str())
        .any(|url| url.starts_with("http"))
}

fn n_above_one(body: &Value) -> bool {
    body.get("n").is_some_and(|n| *n != 1)
}

/// [Reasoning models](https://platform.openai.com/docs/guides/reasoning) reject `max_tokens`.
fn openai(b: &Value) -> Option<&'static str> {
    first([(has(b, &["max_tokens"]), "reasoning models reject `max_tokens`")])
}

/// [OpenAI SDK compatibility](https://platform.claude.com/docs/en/api/openai-sdk).
fn anthropic(b: &Value) -> Option<&'static str> {
    let ignored = [
        "logprobs",
        "metadata",
        "prediction",
        "presence_penalty",
        "frequency_penalty",
        "seed",
        "service_tier",
        "audio",
        "logit_bias",
        "store",
        "user",
        "modalities",
        "top_logprobs",
        "reasoning_effort",
    ];
    let format = &b["response_format"];
    let tools = b["tools"].as_array().cloned().unwrap_or_default();
    let unnamed_roles = ["system", "developer", "tool"];
    first([
        (n_above_one(b), "`n` must be exactly 1"),
        (
            !format.is_null() && !(format["type"] == "json_schema" && format["json_schema"]["strict"] == true),
            "only `json_schema` with `strict: true`",
        ),
        (
            part_types(b).iter().any(|t| t == "input_audio" || t == "file"),
            "`input_audio` and `file` parts return 400",
        ),
        (
            tools.iter().any(|t| t["function"]["strict"] == true),
            "`strict` on tools is ignored",
        ),
        (
            messages(b)
                .iter()
                .any(|m| unnamed_roles.iter().any(|r| m["role"] == *r) && m.get("name").is_some()),
            "`name` is ignored",
        ),
        (has(b, &ignored), "ignored parameter"),
    ])
}

/// [mistral-common's validator](https://github.com/mistralai/mistral-common/blob/main/src/mistral_common/protocol/instruct/validator.py).
fn mistral(b: &Value) -> Option<&'static str> {
    let valid = |id: &Value| {
        id.as_str()
            .is_some_and(|id| id.len() == 9 && id.bytes().all(|c| c.is_ascii_alphanumeric()))
    };
    let messages = messages(b);
    let calls = messages.iter().filter_map(|m| m["tool_calls"].as_array()).flatten();
    let last = messages.last().cloned().unwrap_or_default();
    let last_ok =
        last["role"] == "user" || last["role"] == "tool" || (last["role"] == "assistant" && last["prefix"] == true);
    first([
        (
            messages.iter().any(|m| m["role"] == "developer"),
            "roles are system, user, assistant and tool",
        ),
        (
            calls.into_iter().any(|c| !valid(&c["id"])),
            "tool call IDs are nine letters and digits",
        ),
        (
            messages
                .iter()
                .any(|m| m["role"] == "tool" && !valid(&m["tool_call_id"])),
            "tool call IDs are nine letters and digits",
        ),
        (
            !last_ok,
            "the last message is the user's, a tool's or an assistant prefix",
        ),
    ])
}

/// [OpenAI compatibility](https://console.groq.com/docs/openai), [structured outputs](https://console.groq.com/docs/structured-outputs).
fn groq(b: &Value) -> Option<&'static str> {
    first([
        (
            has(b, &["logprobs", "logit_bias", "top_logprobs"]),
            "400 for `logprobs`, `logit_bias`, `top_logprobs`",
        ),
        (
            messages(b).iter().any(|m| m.get("name").is_some()),
            "400 for `messages[].name`",
        ),
        (n_above_one(b), "`n` must be 1"),
        (
            b["stream"] == true && b["response_format"]["type"] == "json_schema",
            "no streaming with structured outputs",
        ),
    ])
}

/// [Create chat completion](https://api-docs.deepseek.com/api/create-chat-completion), [thinking mode](https://api-docs.deepseek.com/guides/thinking_mode).
fn deepseek(b: &Value) -> Option<&'static str> {
    let listed = [
        "messages",
        "model",
        "thinking",
        "reasoning_effort",
        "max_tokens",
        "response_format",
        "stop",
        "stream",
        "stream_options",
        "temperature",
        "top_p",
        "tools",
        "tool_choice",
        "safety_check",
        "title",
        "logprobs",
        "top_logprobs",
        "user_id",
        "frequency_penalty",
        "presence_penalty",
    ];
    let messages = messages(b);
    let tools = b["tools"].as_array().is_some_and(|t| !t.is_empty());
    let thinking = b["thinking"]["type"] != "disabled" && b["reasoning_effort"] != "none";
    let forced = b["tool_choice"] == "required" || b["tool_choice"].is_object();
    let format = b["response_format"]["type"].as_str();
    first([
        (unlisted(b, &listed), "not a documented parameter"),
        (
            has(b, &["frequency_penalty", "presence_penalty"]),
            "penalties have no effect",
        ),
        (
            !matches!(format, None | Some("text" | "json_object")),
            "`response_format` is `text` or `json_object`",
        ),
        (
            b.get("stream_options").is_some() && b["stream"] != true,
            "`stream_options` needs `stream`",
        ),
        (
            messages
                .iter()
                .any(|m| m["role"] == "system" && !m["content"].is_string()),
            "system content is a string",
        ),
        (
            messages
                .iter()
                .any(|m| m["role"] == "assistant" && m["content"].is_array()),
            "assistant content is a string or null",
        ),
        (
            tools
                && messages
                    .iter()
                    .any(|m| m["role"] == "assistant" && m.get("reasoning_content").is_none()),
            "with tools, every earlier turn carries `reasoning_content`",
        ),
        (thinking && forced, "no forced tool choice in thinking mode"),
    ])
}

/// [Chat completions](https://docs.x.ai/developers/rest-api-reference/inference/chat-completions).
fn xai(b: &Value) -> Option<&'static str> {
    first([
        (has(b, &["logit_bias"]), "`logit_bias` is unsupported"),
        (has(b, &["logprobs", "top_logprobs"]), "ignored by grok-4.20 and newer"),
        (
            has(b, &["frequency_penalty", "presence_penalty", "stop"]),
            "not supported by reasoning models",
        ),
    ])
}

/// Both token limits at once; Cerebras and Fireworks take one as the alias of the other.
fn both_limits(body: &Value) -> bool {
    has(body, &["max_tokens"]) && has(body, &["max_completion_tokens"])
}

/// [Chat completions](https://inference-docs.cerebras.ai/api-reference/chat-completions).
fn cerebras(b: &Value) -> Option<&'static str> {
    first([
        (
            both_limits(b),
            "do not send both `max_tokens` and `max_completion_tokens`",
        ),
        (n_above_one(b), "`n` is 1"),
        (remote_images(b), "images only as data URIs"),
        (
            b["stream"] == true && b["response_format"]["type"] == "json_object",
            "no `json_object` with streaming",
        ),
    ])
}

/// [OpenAI compatibility](https://docs.together.ai/docs/openai-api-compatibility).
fn together(b: &Value) -> Option<&'static str> {
    first([
        (has(b, &["logit_bias"]), "`logit_bias` is not supported on most models"),
        (
            has(b, &["service_tier", "metadata", "prediction"]) || b["store"] == true,
            "accepted but ignored",
        ),
    ])
}

/// [Create chat completion](https://docs.fireworks.ai/api-reference/post-chatcompletions): the
/// request schema, which forbids other properties.
fn fireworks(b: &Value) -> Option<&'static str> {
    let listed = [
        "model",
        "messages",
        "tools",
        "tool_choice",
        "stream",
        "response_format",
        "temperature",
        "top_k",
        "top_p",
        "min_p",
        "typical_p",
        "mirostat_target",
        "mirostat_lr",
        "seed",
        "echo",
        "echo_last",
        "ignore_eos",
        "speculation",
        "prediction",
        "metadata",
        "reasoning_effort",
        "reasoning_history",
        "thinking",
        "return_token_ids",
        "prompt_token_ids",
        "functions",
        "function_call",
        "prompt_truncate_len",
        "parallel_tool_calls",
        "safe_tokenization",
        "user",
        "prompt_cache_key",
        "prompt_cache_isolation_key",
        "raw_output",
        "perf_metrics_in_response",
        "stream_options",
        "n",
        "service_tier",
        "stop",
        "max_tokens",
        "max_completion_tokens",
        "presence_penalty",
        "frequency_penalty",
        "repetition_penalty",
        "logprobs",
        "top_logprobs",
        "sampling_mask",
        "logit_bias",
        "context_length_exceeded_behavior",
    ];
    first([
        (unlisted(b, &listed), "additional properties are not allowed"),
        (
            both_limits(b),
            "`max_completion_tokens` cannot be combined with `max_tokens`",
        ),
        (
            part_types(b)
                .iter()
                .any(|t| !["text", "image_url", "video_url"].contains(&t.as_str())),
            "parts are text, image_url and video_url",
        ),
    ])
}

/// [Parameters](https://openrouter.ai/docs/api-reference/parameters): what it does not list
/// reaches providers that may ignore it.
fn openrouter(b: &Value) -> Option<&'static str> {
    first([(
        n_above_one(b) || has(b, &["service_tier", "prediction", "metadata", "modalities", "audio"]),
        "not a listed parameter",
    )])
}

/// Seen live on 2026-12-05: `n` above 1 is rejected, on every model. Seen live on
/// 2026-12-09: models that answer chat completions natively ignore `web_search_options`,
/// and the others reject it.
fn opencode(b: &Value) -> Option<&'static str> {
    first([
        (n_above_one(b), "`n` above 1 is rejected"),
        (has(b, &["web_search_options"]), "no web search"),
    ])
}

/// [Docs](https://ablitron.com/docs), and seen live on 2026-12-06: fields it does not take
/// get 400, as do `n` above 1, both limits, limits outside 1 to 16,384, and audio and
/// file parts; image URLs, more than four stops, `allowed_tools`, custom tools and an
/// empty tool list get 502. Without a limit, answers stop at 2,048 tokens; stops also cut
/// the reasoning; `seed`, `logprobs` and message names are ignored; `tool_choice: "none"`
/// swallows the answer, and Ablitron Pro ignores forced calls.
fn ablitron(b: &Value) -> Option<&'static str> {
    let listed = [
        "model",
        "messages",
        "stream",
        "stream_options",
        "max_tokens",
        "max_completion_tokens",
        "temperature",
        "top_p",
        "top_k",
        "min_p",
        "frequency_penalty",
        "presence_penalty",
        "repetition_penalty",
        "logit_bias",
        "logprobs",
        "top_logprobs",
        "seed",
        "stop",
        "n",
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "response_format",
        "reasoning_effort",
        "verbosity",
        "service_tier",
        "prediction",
        "metadata",
        "store",
        "user",
        "safety_identifier",
        "prompt_cache_key",
        "modalities",
    ];
    let limit = b["max_completion_tokens"].as_u64().or(b["max_tokens"].as_u64());
    first([
        (unlisted(b, &listed), "unsupported request field"),
        (n_above_one(b), "only `n` 1"),
        (both_limits(b), "one output limit"),
        (
            limit.is_none_or(|limit| !(1..=16_384).contains(&limit)),
            "an output limit of 1 to 16,384 tokens, else 2,048",
        ),
        (has(b, &["stop"]), "stop sequences also cut the reasoning"),
        (has(b, &["seed", "logprobs", "top_logprobs"]), "ignored"),
        (
            has(b, &["tool_choice"]) && b["tool_choice"] != "auto",
            "`none` swallows the answer, forced calls are ignored",
        ),
        (
            b["tools"]
                .as_array()
                .is_some_and(|t| t.is_empty() || t.iter().any(|t| t["type"] != "function")),
            "only function tools, at least one",
        ),
        (remote_images(b), "image URLs fail"),
        (
            part_types(b).iter().any(|t| t != "text" && t != "image_url"),
            "only text and image parts",
        ),
        (messages(b).iter().any(|m| m.get("name").is_some()), "`name` is ignored"),
    ])
}

/// Seen live on 2026-12-15, as Entrim documents no parameters: `n` above 1, `functions`,
/// custom tools and audio parts get 400, `allowed_tools` 500; stops also cut the
/// reasoning; `seed` does not repeat answers; message names, `web_search_options` and
/// audio answers are ignored; an image URL that slopfarm fetches did not load.
fn entrim(b: &Value) -> Option<&'static str> {
    first([
        (n_above_one(b), "only `n` 1"),
        (has(b, &["functions", "function_call"]), "`functions` gets 400"),
        (has(b, &["stop"]), "stop sequences also cut the reasoning"),
        (has(b, &["seed"]), "`seed` does not repeat answers"),
        (has(b, &["web_search_options", "audio"]), "ignored"),
        (b["tool_choice"]["type"] == "allowed_tools", "`allowed_tools` gets 500"),
        (
            b["tools"]
                .as_array()
                .is_some_and(|t| t.iter().any(|t| t["type"] != "function")),
            "only function tools",
        ),
        (part_types(b).iter().any(|t| t == "input_audio"), "audio parts get 400"),
        (remote_images(b), "image URLs may not load"),
        (messages(b).iter().any(|m| m.get("name").is_some()), "`name` is ignored"),
    ])
}

/// Codex documents no API. Its request fields, as the Codex CLI sends them
/// (`codex-rs/codex-api`, rust-v0.178.0), and `max_output_tokens`, seen live on 2026-12-16,
/// as were 400 for `temperature`, `top_p` and system messages; on 2026-12-17 400 for
/// `tool_choice: "required"` without tools. It streams, stores nothing, takes function and
/// custom tools, text and image parts, and images inline, as Codex sends them.
fn codex(b: &Value) -> Option<&'static str> {
    let listed = [
        "model",
        "instructions",
        "input",
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "reasoning",
        "store",
        "stream",
        "include",
        "service_tier",
        "prompt_cache_key",
        "text",
        "client_metadata",
        "max_output_tokens",
    ];
    let input = b["input"].as_array().cloned().unwrap_or_default();
    let parts: Vec<_> = (input.iter())
        .filter_map(|item| item["content"].as_array().cloned())
        .flatten()
        .collect();
    let kinds = ["input_text", "input_image", "output_text", "refusal"];
    first([
        (unlisted(b, &listed), "not a request field"),
        (
            b["stream"] != true || b["store"] != false,
            "it streams and stores nothing",
        ),
        (
            input.iter().any(|item| item["role"] == "system"),
            "system messages are not allowed",
        ),
        (
            b.get("tools").is_none() && b.get("tool_choice").is_some(),
            "a tool choice needs tools",
        ),
        (
            b["tools"]
                .as_array()
                .is_some_and(|t| t.iter().any(|t| t["type"] != "function" && t["type"] != "custom")),
            "function and custom tools",
        ),
        (
            parts.iter().any(|p| !kinds.iter().any(|kind| p["type"] == *kind)),
            "text and image parts",
        ),
        (
            parts
                .iter()
                .any(|p| p["image_url"].as_str().is_some_and(|url| url.starts_with("http"))),
            "images inline",
        ),
    ])
}

/// [Chat completions](https://doc.openlux.ai/en/reference/): its request body; seen live on
/// 2026-12-06, the groups that resell Codex return one choice and ignore `stop`.
fn openlux(b: &Value) -> Option<&'static str> {
    let listed = [
        "messages",
        "model",
        "enable_thinking",
        "extra_body",
        "frequency_penalty",
        "logit_bias",
        "max_completion_tokens",
        "max_tokens",
        "n",
        "parallel_tool_calls",
        "presence_penalty",
        "reasoning_effort",
        "response_format",
        "seed",
        "stop",
        "stream",
        "stream_options",
        "temperature",
        "tool_choice",
        "tools",
        "top_p",
        "user",
        "web_search_options",
    ];
    first([
        (unlisted(b, &listed), "not a listed parameter"),
        (n_above_one(b), "one choice whatever `n` is"),
        (has(b, &["stop"]), "`stop` is ignored"),
    ])
}

/// [OpenAI-compatible server](https://docs.vllm.ai/en/latest/serving/online_serving/openai_compatible_server/).
fn vllm(b: &Value) -> Option<&'static str> {
    first([(has(b, &["user"]), "`user` is ignored")])
}

/// [Sonar API](https://docs.perplexity.ai): the request schema.
fn perplexity(b: &Value) -> Option<&'static str> {
    let listed = [
        "model",
        "messages",
        "max_tokens",
        "stream",
        "stream_mode",
        "stop",
        "temperature",
        "top_p",
        "response_format",
        "reasoning_effort",
        "web_search_options",
        "disable_search",
        "enable_search_classifier",
        "image_domain_filter",
        "image_format_filter",
        "language_preference",
        "last_updated_after_filter",
        "last_updated_before_filter",
        "return_images",
        "return_related_questions",
        "search_after_date_filter",
        "search_before_date_filter",
        "search_domain_filter",
        "search_language_filter",
        "search_mode",
        "search_recency_filter",
    ];
    first([(unlisted(b, &listed), "not in the request schema")])
}

/// [Compatibility API](https://docs.cohere.com/docs/compatibility-api): supported parameters.
fn cohere(b: &Value) -> Option<&'static str> {
    let listed = [
        "model",
        "messages",
        "stream",
        "reasoning_effort",
        "response_format",
        "tools",
        "temperature",
        "max_tokens",
        "stop",
        "seed",
        "top_p",
        "frequency_penalty",
        "presence_penalty",
    ];
    first([
        (unlisted(b, &listed), "not a supported parameter"),
        (
            has(b, &["reasoning_effort"]) && b["reasoning_effort"] != "none" && b["reasoning_effort"] != "high",
            "`reasoning_effort` is `none` or `high`",
        ),
    ])
}

/// [OpenAI SDK](https://platform.minimax.io/docs/api-reference/text-openai-api): request
/// parameters, `n` only 1, text, image and video parts, function tools; `service_tier`
/// from the [pricing](https://platform.minimax.io/docs/pricing/overview).
fn minimax(b: &Value) -> Option<&'static str> {
    let listed = [
        "model",
        "messages",
        "thinking",
        "reasoning_effort",
        "reasoning_split",
        "stream",
        "stream_options",
        "max_completion_tokens",
        "max_tokens",
        "temperature",
        "top_p",
        "tools",
        "service_tier",
    ];
    let efforts = ["low", "medium", "high", "xhigh", "max"];
    let parts = ["text", "image_url", "video_url"];
    first([
        (unlisted(b, &listed), "not a supported parameter"),
        (
            has(b, &["reasoning_effort"]) && !efforts.iter().any(|e| b["reasoning_effort"] == *e),
            "`reasoning_effort` from `low` to `max`",
        ),
        (
            part_types(b).iter().any(|t| !parts.contains(&t.as_str())),
            "only text, image and video parts",
        ),
        (
            b["tools"]
                .as_array()
                .is_some_and(|t| t.iter().any(|t| t["type"] != "function")),
            "only function tools",
        ),
    ])
}

/// [Chat completions](https://lmstudio.ai/docs/developer/openai-compat/chat-completions), [structured output](https://lmstudio.ai/docs/developer/openai-compat/structured-output).
fn lmstudio(b: &Value) -> Option<&'static str> {
    let listed = [
        "model",
        "top_p",
        "top_k",
        "messages",
        "temperature",
        "max_tokens",
        "stream",
        "stop",
        "presence_penalty",
        "frequency_penalty",
        "logit_bias",
        "repeat_penalty",
        "seed",
        "tools",
        "response_format",
    ];
    first([
        (unlisted(b, &listed), "not a supported parameter"),
        (
            has(b, &["response_format"]) && b["response_format"]["type"] != "json_schema",
            "`response_format` is `json_schema`",
        ),
    ])
}

/// [Chat completions](https://vercel.com/docs/ai-gateway/sdks-and-apis/openai-chat-completions/chat-completions).
fn vercel(b: &Value) -> Option<&'static str> {
    let listed = [
        "model",
        "messages",
        "stream",
        "temperature",
        "max_tokens",
        "max_completion_tokens",
        "top_p",
        "frequency_penalty",
        "presence_penalty",
        "stop",
        "safety_identifier",
        "tools",
        "tool_choice",
        "response_format",
        "reasoning",
        "reasoning_effort",
        "providerOptions",
        "provider",
        "models",
    ];
    first([
        (unlisted(b, &listed), "not a supported parameter"),
        (
            part_types(b)
                .iter()
                .any(|t| !["text", "image_url", "file"].contains(&t.as_str())),
            "parts are text, image_url and file",
        ),
    ])
}

/// [`openai/openai.go`](https://github.com/ollama/ollama/blob/main/openai/openai.go): Go
/// drops the fields its request struct lacks.
fn ollama(b: &Value) -> Option<&'static str> {
    let listed = [
        "model",
        "messages",
        "stream",
        "stream_options",
        "max_tokens",
        "seed",
        "stop",
        "temperature",
        "frequency_penalty",
        "presence_penalty",
        "top_p",
        "response_format",
        "tools",
        "reasoning",
        "reasoning_effort",
        "logprobs",
        "top_logprobs",
        "keep_alive",
    ];
    first([
        (unlisted(b, &listed), "not in the request struct, so ignored"),
        (remote_images(b), "image URLs are not supported"),
        (
            part_types(b)
                .iter()
                .any(|t| !["text", "image_url", "input_audio"].contains(&t.as_str())),
            "invalid message format",
        ),
        (
            messages(b).iter().any(|m| m["role"] == "developer"),
            "chat templates know no developer role",
        ),
    ])
}

/// [OpenAI functions](https://localai.io/docs/api/openai-functions/): parallel calls are a model setting.
fn localai(b: &Value) -> Option<&'static str> {
    first([(
        has(b, &["parallel_tool_calls"]),
        "`parallel_tool_calls` is not a request field",
    )])
}

/// Seen live with KoboldCpp 1.124: one choice whatever `n` is, and no tool call for
/// `tool_choice: "required"`.
fn koboldcpp(b: &Value) -> Option<&'static str> {
    let forced = b["tool_choice"] == "required" || b["tool_choice"].is_object();
    first([
        (n_above_one(b), "`n` is ignored"),
        (forced, "a forced tool choice is not enforced"),
    ])
}

/// [OpenAI compatibility](https://docs.mistralrs.dev/reference/openai-compatibility/), and
/// seen live with mistral.rs 0.9.5 and a text model: `n` above 1 and content parts fail
/// with 500, and a required tool choice calls tools until the token limit.
fn mistralrs(b: &Value) -> Option<&'static str> {
    let forced = b["tool_choice"] == "required" || b["tool_choice"].is_object();
    let text_parts = |m: &Value| {
        m["content"]
            .as_array()
            .is_some_and(|parts| parts.iter().all(|p| p["type"] == "text"))
    };
    first([
        (n_above_one(b), "`n` above 1 failed"),
        (forced, "a forced tool choice never ends"),
        (messages(b).iter().any(text_parts), "text parts failed"),
        (
            b["response_format"]["type"] == "json_object",
            "`json_object` is rejected",
        ),
        (
            has(b, &["user", "metadata", "service_tier", "parallel_tool_calls"]) || b["store"] == true,
            "silently ignored",
        ),
    ])
}

/// [server README](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md)
/// and `server-common.cpp`.
fn llamacpp(b: &Value) -> Option<&'static str> {
    let logprobs = b["logprobs"] == true;
    first([
        (
            logprobs && b["stream"] == true && has(b, &["tools"]),
            "`logprobs` with tools in a stream",
        ),
        (
            has(b, &["top_logprobs"]) && !logprobs,
            "`top_logprobs` without `logprobs`",
        ),
    ])
}

/// No rules: Gemini, Requesty, Cloudflare, Portkey, SGLang and TGI document nothing as
/// unsupported.
fn generic(_: &Value) -> Option<&'static str> {
    None
}

const PROVIDERS: [(&str, Rules); 34] = [
    ("generic", generic),
    ("openai", openai),
    ("azure", openai),
    ("gemini", generic),
    ("requesty", generic),
    ("cloudflare", generic),
    ("portkey", generic),
    ("sglang", generic),
    ("tgi", generic),
    ("llamacpp", llamacpp),
    ("anthropic", anthropic),
    ("mistral", mistral),
    ("groq", groq),
    ("deepseek", deepseek),
    ("xai", xai),
    ("cerebras", cerebras),
    ("together", together),
    ("fireworks", fireworks),
    ("openrouter", openrouter),
    ("opencode", opencode),
    ("ablitron", ablitron),
    ("entrim", entrim),
    ("openlux", openlux),
    ("codex", codex),
    ("vllm", vllm),
    ("perplexity", perplexity),
    ("cohere", cohere),
    ("minimax", minimax),
    ("lmstudio", lmstudio),
    ("vercel", vercel),
    ("ollama", ollama),
    ("localai", localai),
    ("koboldcpp", koboldcpp),
    ("mistralrs", mistralrs),
];

/// The whole API, a feature at a time, with an image at `image`.
fn requests(image: &str) -> Vec<(&'static str, Value)> {
    let f = json!({"type": "function", "function": {"name": "f", "parameters": {"type": "object", "properties": {}}}});
    let g = json!({"type": "function", "function": {"name": "g", "parameters": {"type": "object", "properties": {}}}});
    let strict = json!({"type": "function", "function": {"name": "f", "strict": true, "parameters": {"type": "object", "properties": {}, "required": [], "additionalProperties": false}}});
    let user = |content: Value| json!([{"role": "user", "content": content}]);
    let history = json!([
        {"role": "user", "content": "weather?"},
        {"role": "assistant", "content": null, "tool_calls": [{"id": "call_abcdefghijklmnop", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "call_abcdefghijklmnop", "content": "sunny"}
    ]);
    vec![
        ("plain", json!({})),
        ("n", json!({"n": 2})),
        ("stop", json!({"stop": ["END"]})),
        ("seed", json!({"seed": 1})),
        ("sampling", json!({"temperature": 0.5, "top_p": 0.9})),
        ("penalties", json!({"presence_penalty": 0.1, "frequency_penalty": 0.1})),
        ("logprobs", json!({"logprobs": true, "top_logprobs": 2})),
        ("logit_bias", json!({"logit_bias": {"50256": -100}})),
        ("max_tokens", json!({"max_tokens": 50})),
        ("max_completion_tokens", json!({"max_completion_tokens": 50})),
        ("both_limits", json!({"max_tokens": 50, "max_completion_tokens": 40})),
        ("user", json!({"user": "u1"})),
        ("safety_identifier", json!({"safety_identifier": "u1"})),
        ("metadata", json!({"metadata": {"k": "v"}})),
        ("store", json!({"store": true})),
        ("moderation", json!({"moderation": {"model": "omni-moderation-latest"}})),
        ("service_tier", json!({"service_tier": "auto"})),
        (
            "prediction",
            json!({"prediction": {"type": "content", "content": "ok"}}),
        ),
        ("reasoning_effort", json!({"reasoning_effort": "medium"})),
        ("no_reasoning", json!({"reasoning_effort": "none"})),
        ("verbosity", json!({"verbosity": "low"})),
        ("prompt_cache_key", json!({"prompt_cache_key": "k"})),
        ("web_search", json!({"web_search_options": {}})),
        (
            "audio_output",
            json!({"modalities": ["text", "audio"], "audio": {"voice": "alloy", "format": "wav"}}),
        ),
        ("text_format", json!({"response_format": {"type": "text"}})),
        ("json_object", json!({"response_format": {"type": "json_object"}})),
        (
            "json_schema",
            json!({"response_format": {"type": "json_schema", "json_schema": {"name": "o", "schema": {"type": "object"}}}}),
        ),
        ("tools", json!({"tools": [f]})),
        ("empty_tools", json!({"tools": [], "messages": history})),
        ("strict_tools", json!({"tools": [strict]})),
        ("tool_choice_auto", json!({"tools": [f], "tool_choice": "auto"})),
        ("tool_choice_none", json!({"tools": [f], "tool_choice": "none"})),
        ("tool_choice_required", json!({"tools": [f], "tool_choice": "required"})),
        (
            "tool_choice_named",
            json!({"tools": [f], "tool_choice": {"type": "function", "function": {"name": "f"}}}),
        ),
        (
            "allowed_tools",
            json!({"tools": [f, g], "tool_choice": {"type": "allowed_tools", "allowed_tools": {"mode": "auto", "tools": [{"type": "function", "function": {"name": "f"}}]}}}),
        ),
        (
            "parallel_tool_calls",
            json!({"tools": [f], "parallel_tool_calls": false}),
        ),
        (
            "functions",
            json!({"functions": [{"name": "f", "parameters": {"type": "object"}}], "function_call": "auto"}),
        ),
        ("tool_history", json!({"tools": [f], "messages": history})),
        (
            "developer",
            json!({"messages": [{"role": "developer", "content": "be brief"}, {"role": "user", "content": "hi"}]}),
        ),
        (
            "system_parts",
            json!({"messages": [{"role": "system", "content": [{"type": "text", "text": "be brief"}]}, {"role": "user", "content": "hi"}]}),
        ),
        (
            "names",
            json!({"messages": [{"role": "system", "name": "boss", "content": "be brief"}, {"role": "user", "name": "alice", "content": "hi"}]}),
        ),
        (
            "breakpoint",
            json!({"messages": [{"role": "system", "content": [{"type": "text", "text": "be brief", "prompt_cache_breakpoint": {"mode": "explicit"}}]}, {"role": "user", "content": "hi"}]}),
        ),
        (
            "text_parts",
            json!({"messages": user(json!([{"type": "text", "text": "hi"}]))}),
        ),
        (
            "remote_image",
            json!({"messages": user(json!([{"type": "image_url", "image_url": {"url": image}}]))}),
        ),
        (
            "data_image",
            json!({"messages": user(json!([{"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}}]))}),
        ),
        (
            "file",
            json!({"messages": user(json!([{"type": "file", "file": {"filename": "a.pdf", "file_data": "data:application/pdf;base64,JVBERi0="}}]))}),
        ),
        (
            "input_audio",
            json!({"messages": user(json!([{"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}}]))}),
        ),
        ("stream_usage", json!({"stream_options": {"include_usage": true}})),
    ]
}

/// A provider that answers what its documentation allows and records what it does not,
/// with chat completions or, for Codex, the Responses API.
fn provider(rules: Rules, broken: Arc<Mutex<Vec<String>>>) -> Router {
    let refused = move |body: &Value| {
        let reason = rules(body)?;
        broken.lock().unwrap().push(format!("{reason}: {body}"));
        let error = json!({"error": {"message": reason, "type": "invalid_request_error"}});
        Some((StatusCode::BAD_REQUEST, axum::Json(error)).into_response())
    };
    let respond = refused.clone();
    let respond = move |axum::Json(body): axum::Json<Value>| async move {
        if let Some(refusal) = respond(&body) {
            return refusal;
        }
        sse([
            json!({"type": "response.created", "response": {"id": "up", "created_at": 1, "model": "m"}}),
            json!({"type": "response.output_text.delta", "delta": "ok"}),
            json!({"type": "response.completed", "response": {"usage": {"input_tokens": 3, "output_tokens": 2,
                "total_tokens": 5}}}),
        ])
    };
    let answer = move |axum::Json(body): axum::Json<Value>| async move {
        if let Some(refusal) = refused(&body) {
            return refusal;
        }
        let n = body["n"].as_u64().unwrap_or(1);
        let usage = json!({"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5});
        if body["stream"] == true {
            let mut events: Vec<Value> = (0..n)
                .map(|i| {
                    chunk(
                        "m",
                        json!([{"index": i, "delta": {"role": "assistant", "content": "ok"}}]),
                    )
                })
                .chain((0..n).map(|i| chunk("m", json!([{"index": i, "delta": {}, "finish_reason": "stop"}]))))
                .collect();
            if body["stream_options"]["include_usage"] == true {
                let mut last = chunk("m", json!([]));
                last["usage"] = usage;
                events.push(last);
            }
            return sse(events);
        }
        let choices: Vec<Value> = (0..n)
            .map(|i| json!({"index": i, "finish_reason": "stop", "message": {"role": "assistant", "content": "ok"}}))
            .collect();
        axum::Json(json!({"id": "up", "object": "chat.completion", "created": 1, "model": "m", "usage": usage, "choices": choices}))
            .into_response()
    };
    Router::new()
        .route("/v1/chat/completions", post(answer))
        .route("/v1/responses", post(respond))
}

/// What the consumer got, if it is neither a complete answer nor a clean refusal.
async fn check(response: Response, stream: bool, choices: u64) -> Option<String> {
    let status = response.status();
    let text = text(response).await;
    if status == StatusCode::BAD_REQUEST {
        let refused = serde_json::from_str::<Value>(&text).is_ok_and(|e| e["error"]["code"] == "unsupported_feature");
        return (!refused).then_some(text);
    }
    if status != StatusCode::OK {
        return Some(format!("{status}: {text}"));
    }
    let indices: Vec<u64> = if stream {
        if !text.ends_with("data: [DONE]\n\n") {
            return Some(text);
        }
        let mut seen: Vec<u64> = (chunks(&text).iter())
            .flat_map(|c| c["choices"].as_array().cloned().unwrap_or_default())
            .filter_map(|c| c["index"].as_u64())
            .collect();
        seen.sort_unstable();
        seen.dedup();
        seen
    } else {
        let answer: Value = serde_json::from_str(&text).unwrap();
        answer["choices"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["index"].as_u64())
            .collect()
    };
    (indices != (0..choices).collect::<Vec<_>>()).then(|| format!("choices {indices:?}: {text}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn no_request_breaks_a_documented_rule() {
    let broken = Arc::new(Mutex::new(Vec::new()));
    let mut config = String::from("image_networks = [\"127.0.0.0/8\"]\n");
    for (name, rules) in PROVIDERS {
        let base = serve(provider(rules, Arc::clone(&broken))).await;
        config += &format!("[providers.{name}]\nbase_url = \"{base}\"\ndialect = \"{name}\"\n");
    }
    let setup = Arc::new(Setup::new((), temp_dir(), &config).await);
    let image = format!("{}/a.png", serve_images().await);

    // The providers at once, each with its requests one after another.
    let checks = PROVIDERS.map(|(name, _)| {
        let (setup, image) = (Arc::clone(&setup), image.clone());
        tokio::spawn(async move {
            let (mut failures, mut refused) = (Vec::new(), 0);
            for (label, extra) in requests(&image) {
                for stream in [false, true] {
                    if label == "stream_usage" && !stream {
                        continue;
                    }
                    let mut body = json!({"model": format!("internal/{name}/m"), "messages": [{"role": "user", "content": "hi"}], "stream": stream});
                    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
                    let choices = body["n"].as_u64().unwrap_or(1);
                    let response = setup.post(None, &body).await;
                    refused += u32::from(response.status() == StatusCode::BAD_REQUEST);
                    if let Some(problem) = check(response, stream, choices).await {
                        failures.push(format!("{name} {label} stream={stream}: {problem}"));
                    }
                }
            }
            if name == "generic" {
                assert_eq!(refused, 0, "a provider without quirks gets the whole API");
            }
            failures
        })
    });
    let mut failures = Vec::new();
    for check in checks {
        failures.extend(check.await.unwrap());
    }
    let broken = broken.lock().unwrap();
    assert!(
        broken.is_empty(),
        "requests that break a documented rule:\n{}",
        broken.join("\n")
    );
    assert!(
        failures.is_empty(),
        "answers that are neither complete nor refused:\n{}",
        failures.join("\n")
    );
}
