//! Real-world payloads must survive a parse and serialize round trip unchanged (up to
//! `null` members, which the types omit) and must land in the typed variants.

mod common;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use slopfarm_types::*;

use common::strip_nulls;

fn roundtrip<T: Serialize + DeserializeOwned>(value: Value) -> T {
    let parsed: T = serde_json::from_value(value.clone()).expect("parses");
    let back = serde_json::to_value(&parsed).expect("serializes");
    assert_eq!(strip_nulls(back), strip_nulls(value));
    parsed
}

#[test]
fn chat_request_with_every_feature() {
    let request: ChatRequest = roundtrip(json!({
        "model": "openai/gpt-5",
        "messages": [
            {"role": "developer", "content": "Be terse."},
            {"role": "system", "content": [{"type": "text", "text": "cached", "cache_control": {"type": "ephemeral"}}]},
            {"role": "user", "name": "lennart", "content": [
                {"type": "text", "text": "What is in this image and audio?"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA", "detail": "high"}},
                {"type": "input_audio", "input_audio": {"data": "UklGR", "format": "wav"}},
                {"type": "file", "file": {"filename": "a.pdf", "file_data": "data:application/pdf;base64,JVBER"}},
                {"type": "video_url", "video_url": {"url": "https://example.com/v.mp4"}}
            ]},
            {"role": "assistant", "content": null, "reasoning_content": "hmm", "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "weather", "arguments": "{\"city\":\"Berlin\"}"},
                 "extra_content": {"google": {"thought_signature": "sig"}}},
                {"id": "call_2", "type": "custom", "custom": {"name": "shell", "input": "ls"}}
            ]},
            {"role": "tool", "tool_call_id": "call_1", "content": "sunny"},
            {"role": "assistant", "audio": {"id": "audio_1"}},
            {"role": "assistant", "content": [{"type": "refusal", "refusal": "no"}]}
        ],
        "audio": {"voice": "alloy", "format": "wav"},
        "frequency_penalty": 0.5,
        "logit_bias": {"50256": -100},
        "logprobs": true,
        "top_logprobs": 3,
        "max_tokens": 100,
        "max_completion_tokens": 200,
        "metadata": {"team": "slop"},
        "modalities": ["text", "audio"],
        "n": 2,
        "parallel_tool_calls": false,
        "prediction": {"type": "content", "content": "fn main() {}"},
        "presence_penalty": -0.25,
        "prompt_cache_key": "k",
        "prompt_cache_retention": "24h",
        "reasoning_effort": "xhigh",
        "response_format": {"type": "json_schema", "json_schema": {"name": "answer", "strict": true, "schema": {"type": "object"}}},
        "safety_identifier": "user-1",
        "seed": -7,
        "service_tier": "flex",
        "stop": ["\n\n", "END"],
        "store": false,
        "stream": true,
        "stream_options": {"include_usage": true, "include_obfuscation": false},
        "temperature": 0.7,
        "tool_choice": {"type": "function", "function": {"name": "weather"}},
        "tools": [
            {"type": "function", "function": {"name": "weather", "description": "Weather", "parameters": {"type": "object"}, "strict": true}},
            {"type": "custom", "custom": {"name": "shell", "format": {"type": "text"}}},
            {"type": "web_search_preview"}
        ],
        "top_p": 0.9,
        "user": "legacy",
        "verbosity": "low",
        "web_search_options": {"search_context_size": "high", "user_location": {"type": "approximate"}},
        "top_k": 40,
        "provider": {"order": ["anthropic"]},
        "reasoning": {"effort": "high"}
    }));

    let user = &request.messages[2];
    let Some(Content::Parts(parts)) = &user.content else {
        panic!("parts")
    };
    assert!(matches!(parts[0], ContentPart::Text { .. }));
    assert!(
        matches!(parts[1], ContentPart::ImageUrl { ref image_url, .. } if image_url.detail == Some(ImageDetail::High))
    );
    assert!(matches!(parts[2], ContentPart::InputAudio { .. }));
    assert!(matches!(parts[3], ContentPart::File { .. }));
    assert!(matches!(parts[4], ContentPart::Other(_)));

    let Some(Content::Parts(system)) = &request.messages[1].content else {
        panic!("parts")
    };
    assert!(matches!(&system[0], ContentPart::Text { extra, .. } if extra.contains_key("cache_control")));

    let calls = request.messages[3].tool_calls.as_ref().unwrap();
    assert!(matches!(&calls[0], ToolCall::Function { extra, .. } if extra.contains_key("extra_content")));
    assert!(matches!(calls[1], ToolCall::Custom { .. }));
    assert_eq!(request.messages[3].extra["reasoning_content"], "hmm");

    let tools = request.tools.as_ref().unwrap();
    assert!(matches!(tools[0], Tool::Function { .. }));
    assert!(matches!(tools[1], Tool::Custom { .. }));
    assert!(matches!(tools[2], Tool::Other(_)));

    assert_eq!(request.reasoning_effort, Some(ReasoningEffort::Xhigh));
    assert_eq!(request.service_tier, Some(ServiceTier::Flex));
    assert!(matches!(request.prediction, Some(Prediction::Content { .. })));
    assert!(matches!(
        request.response_format,
        Some(ResponseFormat::JsonSchema { .. })
    ));
    assert!(matches!(
        request.tool_choice,
        Some(ToolChoice::Named(NamedToolChoice::Function { .. }))
    ));
    assert_eq!(request.extra["top_k"], 40);
}

#[test]
fn small_variants() {
    let format: ResponseFormat = roundtrip(json!({"type": "json_object"}));
    assert_eq!(format, ResponseFormat::JsonObject);
    let format: ResponseFormat = roundtrip(json!({"type": "text"}));
    assert_eq!(format, ResponseFormat::Text);
    let format: ResponseFormat = roundtrip(json!({"type": "grammar", "grammar": "root ::= x"}));
    assert!(matches!(format, ResponseFormat::Other(_)));

    let choice: ToolChoice = roundtrip(json!("required"));
    assert_eq!(choice, ToolChoice::Mode(ToolChoiceMode::Required));
    let choice: ToolChoice = roundtrip(json!("any"));
    assert_eq!(choice, ToolChoice::Mode(ToolChoiceMode::Other("any".into())));
    let choice: ToolChoice = roundtrip(
        json!({"type": "allowed_tools", "allowed_tools": {"mode": "auto", "tools": [{"type": "function", "function": {"name": "a"}}]}}),
    );
    assert!(matches!(
        choice,
        ToolChoice::Named(NamedToolChoice::AllowedTools { .. })
    ));

    let stop: Stop = roundtrip(json!("\n"));
    assert_eq!(stop, Stop::One("\n".into()));

    let role: Role = roundtrip(json!("narrator"));
    assert_eq!(role, Role::Other("narrator".into()));
}

#[test]
fn chat_completion_from_openai() {
    let completion: ChatCompletion = roundtrip(json!({
        "id": "chatcmpl-B9MHDbslfkBeAs8l4bebGdFOJ6PeG",
        "object": "chat.completion",
        "created": 1741570283,
        "model": "gpt-4o-2024-08-06",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": "The image shows a wooden boardwalk.",
                "refusal": null,
                "annotations": [{"type": "url_citation", "url_citation": {"start_index": 0, "end_index": 9, "title": "t", "url": "https://u"}}]
            },
            "logprobs": {"content": [{"token": "The", "logprob": -0.01, "bytes": [84, 104, 101], "top_logprobs": [{"token": "A", "logprob": -4.2, "bytes": [65]}]}], "refusal": null},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 1117,
            "completion_tokens": 46,
            "total_tokens": 1163,
            "prompt_tokens_details": {"cached_tokens": 0, "audio_tokens": 0},
            "completion_tokens_details": {"reasoning_tokens": 0, "audio_tokens": 0, "accepted_prediction_tokens": 0, "rejected_prediction_tokens": 0}
        },
        "service_tier": "default",
        "system_fingerprint": "fp_fc9f1d7035"
    }));
    assert_eq!(completion.choices[0].finish_reason, Some(FinishReason::Stop));
    assert!(matches!(
        completion.choices[0].message.annotations.as_deref(),
        Some([Annotation::UrlCitation { .. }])
    ));
    assert_eq!(completion.usage.unwrap().total_tokens, 1163);
}

#[test]
fn chunks_from_openrouter() {
    let chunk: ChatCompletionChunk = roundtrip(json!({
        "id": "gen-1", "provider": "Anthropic", "model": "anthropic/claude-sonnet-4.5",
        "object": "chat.completion.chunk", "created": 1764000000,
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": "", "reasoning": "Let me", "reasoning_details": [{"type": "reasoning.text", "text": "Let me"}]},
                     "finish_reason": null, "native_finish_reason": null, "logprobs": null}]
    }));
    assert_eq!(chunk.choices[0].delta.role, Some(Role::Assistant));
    assert_eq!(chunk.choices[0].delta.extra["reasoning"], "Let me");

    let chunk: ChatCompletionChunk = roundtrip(json!({
        "id": "gen-1", "object": "chat.completion.chunk", "created": 1764000000, "model": "m",
        "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "weather", "arguments": ""}}]}}]
    }));
    let call = &chunk.choices[0].delta.tool_calls.as_ref().unwrap()[0];
    assert_eq!(call.function.as_ref().unwrap().name.as_deref(), Some("weather"));

    let chunk: ChatCompletionChunk = roundtrip(json!({
        "id": "gen-1", "object": "chat.completion.chunk", "created": 1764000000, "model": "m", "choices": [],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15, "cost": 0.0001, "is_byok": false,
                  "prompt_tokens_details": {"cached_tokens": 2}, "completion_tokens_details": {"reasoning_tokens": 3}}
    }));
    assert!(!chunk.has_choices());
    assert_eq!(chunk.usage.unwrap().cost, Some(0.0001));
}

#[test]
fn legacy_completions() {
    let request: CompletionRequest = roundtrip(json!({
        "model": "qwen2.5-coder", "prompt": "fn main() {", "suffix": "}", "max_tokens": 64,
        "echo": false, "best_of": 1, "logprobs": 2, "stream": true, "stop": ["\n\n"]
    }));
    assert_eq!(request.prompt, Some(Prompt::Text("fn main() {".into())));
    let request: CompletionRequest = roundtrip(json!({"model": "m", "prompt": [[1, 2], [3]]}));
    assert_eq!(request.prompt, Some(Prompt::TokenBatches(vec![vec![1, 2], vec![3]])));

    let completion: Completion = roundtrip(json!({
        "id": "cmpl-1", "object": "text_completion", "created": 1, "model": "m",
        "choices": [{"index": 0, "text": " println!()", "finish_reason": "length",
                     "logprobs": {"tokens": [" print"], "token_logprobs": [-0.1], "top_logprobs": [{" print": -0.1}], "text_offset": [11]}}],
        "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6}
    }));
    assert_eq!(completion.choices[0].finish_reason, Some(FinishReason::Length));
}

#[test]
fn models_and_errors() {
    let models: ModelList = roundtrip(json!({
        "object": "list",
        "data": [{"id": "gpt-5", "object": "model", "created": 1, "owned_by": "openai"},
                 {"id": "x/y", "object": "model", "name": "Y", "context_length": 128000, "pricing": {"prompt": "0"}}]
    }));
    assert_eq!(models.data[1].extra["context_length"], 128000);
    // Required members that a provider leaves out are filled in.
    let model: Model = serde_json::from_value(json!({"id": "local"})).unwrap();
    assert_eq!(model.object, "model");

    let wrapped = ErrorBody::from_bytes(
        br#"{"error":{"message":"bad","type":"invalid_request_error","param":"model","code":"model_not_found"}}"#,
    );
    assert_eq!(wrapped.message, "bad");
    assert_eq!(wrapped.kind.as_deref(), Some("invalid_request_error"));
    let numeric = ErrorBody::from_bytes(br#"{"error":{"message":"No auth","code":401}}"#);
    assert_eq!(numeric.code, Some(json!(401)));
    let text = ErrorBody::from_bytes(br#"{"error":"rate limited"}"#);
    assert_eq!(text.message, "rate limited");
    let bare =
        ErrorBody::from_bytes(br#"{"object":"error","message":"vllm says no","type":"BadRequestError","code":400}"#);
    assert_eq!(bare.message, "vllm says no");
    let requesty = ErrorBody::from_bytes(br#"{"error": {"origin": "provider", "message": "upstream overloaded"}}"#);
    assert_eq!(
        (requesty.message.as_str(), &requesty.extra["origin"]),
        ("upstream overloaded", &json!("provider"))
    );
    let portkey = ErrorBody::from_bytes(br#"{"status": "failure", "message": "Invalid config"}"#);
    assert_eq!(portkey.message, "Invalid config");
    let gemini = ErrorBody::from_bytes(
        br#"[{"error": {"code": 400, "message": "API key not valid", "status": "INVALID_ARGUMENT"}}]"#,
    );
    assert_eq!(gemini.message, "API key not valid");
    assert_eq!(gemini.extra["status"], "INVALID_ARGUMENT");
    let fastapi = ErrorBody::from_bytes(br#"{"detail": "Not Found"}"#);
    assert_eq!(fastapi.message, "Not Found");
    let validation = ErrorBody::from_bytes(
        br#"{"detail": [{"loc": ["body", "model"], "msg": "field required", "type": "missing"}]}"#,
    );
    assert_eq!(validation.message, "field required");
    let html = ErrorBody::from_bytes(b"<html>502 Bad Gateway</html>\n");
    assert_eq!(html.message, "<html>502 Bad Gateway</html>");
}

#[test]
fn constructors_serialize_minimally() {
    let request = ChatRequest::new(
        "m",
        vec![Message::system("s"), Message::user("u"), Message::tool("c", "r")],
    );
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        json!({"model": "m", "messages": [
            {"role": "system", "content": "s"},
            {"role": "user", "content": "u"},
            {"role": "tool", "content": "r", "tool_call_id": "c"}
        ]})
    );
}

/// Models fill the properties of a schema in the order it lists them, so a schema that
/// asks for the reasoning before the answer must reach the provider that way.
#[test]
fn schemas_keep_the_order_of_their_properties() {
    let schema = json!({"type": "object", "properties": {"reasoning": {}, "answer": {}}});
    let request: ChatRequest = roundtrip(json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "f", "parameters": schema}}],
        "response_format": {"type": "json_schema", "json_schema": {"name": "s", "schema": schema}},
    }));
    let sent = serde_json::to_string(&request).unwrap();
    let order: Vec<_> = sent
        .match_indices("reasoning")
        .zip(sent.match_indices("answer"))
        .collect();
    assert!(order.len() == 2 && order.iter().all(|((r, _), (a, _))| r < a), "{sent}");
}
