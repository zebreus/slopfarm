//! The Responses API, which OpenAI's Codex backend speaks instead of chat completions:
//! chat requests go there translated, and its events come back as chat completion chunks.
//! See docs/providers.md ("Codex").

use std::collections::HashSet;

use futures_util::StreamExt;
use serde_json::{Value, json};
use slopfarm_types::{
    ChatCompletionChunk, ChatRequest, Content, ContentPart, CustomToolFormat, NamedToolChoice, ResponseFormat, Role,
    Tool, ToolCall, ToolChoice,
};
use tokio::time::Instant;

use crate::normalize::{Choices, Normalize};
use crate::{Chunks, Client, Error, Wire};

/// The type of a detail of reasoning that holds encrypted reasoning, as OpenRouter names it.
pub const ENCRYPTED: &str = "reasoning.encrypted";

impl Client {
    /// Streams a chat request from a provider that speaks the Responses API, waiting until
    /// `start` for the first event.
    pub(crate) async fn respond(
        &self,
        chat: &ChatRequest,
        start: Instant,
    ) -> Result<Chunks<ChatCompletionChunk>, Error> {
        let session = chat.session();
        let body = serde_json::to_vec(&request(chat, session)).expect("JSON values always serialize");
        let events = self.post_events("/responses", body, session, start).await?;
        let mut translation = Translation::default();
        let chunks = events.filter_map(move |event| {
            let chunk = event.and_then(|event| translation.chunk(&event)).transpose();
            std::future::ready(chunk)
        });
        Ok(Box::pin(chunks))
    }
}

/// Events come as they are.
impl Normalize for Value {
    type State = ();

    fn normalize(&mut self, (): &mut ()) {}
}

/// A chat request as a Responses request: streamed, stored nowhere, with the reasoning that
/// the model encrypts for the next turns, and the session as its prompt cache key.
fn request(chat: &ChatRequest, session: Option<u64>) -> Value {
    let custom: HashSet<&str> = (chat.messages.iter())
        .flat_map(|message| message.tool_calls.iter().flatten())
        .filter_map(|call| match call {
            ToolCall::Custom { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    let mut input = Vec::new();
    for message in &chat.messages {
        let content = message.content.as_ref().filter(|content| !empty(content));
        match &message.role {
            Role::Assistant => {
                let details = message.extra.get("reasoning_details").and_then(Value::as_array);
                input.extend(
                    (details.into_iter().flatten())
                        .filter(|d| d["type"] == ENCRYPTED)
                        .map(|detail| json!({"type": "reasoning", "summary": [], "encrypted_content": detail["data"]})),
                );
                let refusal = (message.refusal.iter()).map(|refusal| json!({"type": "refusal", "refusal": refusal}));
                let mut parts = content.map(|content| parts(content, "output_text")).unwrap_or_default();
                parts.extend(refusal);
                if !parts.is_empty() {
                    input.push(json!({"type": "message", "role": "assistant", "content": parts}));
                }
                input.extend(message.tool_calls.iter().flatten().map(|call| match call {
                    ToolCall::Function { id, function, .. } => json!({"type": "function_call", "call_id": id,
                        "name": function.name, "arguments": function.arguments}),
                    ToolCall::Custom { id, custom, .. } => json!({"type": "custom_tool_call", "call_id": id,
                        "name": custom.name, "input": custom.input}),
                    ToolCall::Other(other) => other.clone(),
                }));
            }
            Role::Tool => {
                let id = message.tool_call_id.as_deref().unwrap_or_default();
                let kind = match custom.contains(id) {
                    true => "custom_tool_call_output",
                    false => "function_call_output",
                };
                let output = match content {
                    Some(Content::Text(text)) => json!(text),
                    Some(content) => json!(parts(content, "input_text")),
                    None => json!(""),
                };
                input.push(json!({"type": kind, "call_id": id, "output": output}));
            }
            // Codex takes no system messages, but developer messages.
            role => {
                let role = if *role == Role::System {
                    "developer"
                } else {
                    role.as_str()
                };
                let parts = content.map(|content| parts(content, "input_text")).unwrap_or_default();
                input.push(json!({"type": "message", "role": role, "content": parts}));
            }
        }
    }
    let tools: Vec<_> = (chat.tools.iter().flatten())
        .map(|tool| match tool {
            // Function tools are strict in the Responses API unless they say otherwise,
            // and loose in chat completions.
            Tool::Function { function, .. } => compact(json!({"type": "function", "name": function.name,
                "description": function.description,
                "parameters": function.parameters.clone().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                "strict": function.strict.unwrap_or(false)})),
            Tool::Custom { custom, .. } => {
                let format = custom.format.as_ref().map(|format| match format {
                    CustomToolFormat::Text { .. } => json!({"type": "text"}),
                    CustomToolFormat::Grammar { grammar, .. } => json!({"type": "grammar",
                        "syntax": grammar.syntax, "definition": grammar.definition}),
                    CustomToolFormat::Other(other) => other.clone(),
                });
                compact(json!({"type": "custom", "name": custom.name, "description": custom.description, "format": format}))
            }
            Tool::Other(other) => other.clone(),
        })
        .collect();
    let tool_choice = chat.tool_choice.as_ref().map(|choice| match choice {
        ToolChoice::Mode(mode) => json!(mode),
        ToolChoice::Named(NamedToolChoice::Function { function, .. }) => {
            json!({"type": "function", "name": function.name})
        }
        ToolChoice::Named(NamedToolChoice::Custom { custom, .. }) => json!({"type": "custom", "name": custom.name}),
        ToolChoice::Named(other) => json!(other),
    });
    let format = match &chat.response_format {
        Some(ResponseFormat::JsonSchema {
            json_schema: schema, ..
        }) => compact(json!({"type": "json_schema",
            "name": schema.name, "description": schema.description, "schema": schema.schema, "strict": schema.strict})),
        _ => Value::Null,
    };
    let text = compact(json!({"verbosity": chat.verbosity, "format": format}));
    // A choice among no tools means nothing, and Codex rejects `required` without tools.
    let tools = (!tools.is_empty()).then_some(tools);
    let (tool_choice, parallel_tool_calls) = match tools {
        Some(_) => (tool_choice, chat.parallel_tool_calls),
        None => (None, None),
    };
    compact(json!({
        "model": chat.model,
        "input": input,
        "tools": tools,
        "tool_choice": tool_choice,
        "parallel_tool_calls": parallel_tool_calls,
        "reasoning": compact(json!({"effort": chat.reasoning_effort, "summary": "auto"})),
        "text": (text != json!({})).then_some(text),
        "max_output_tokens": chat.max_completion_tokens,
        // The session, as the `session-id` header names it too, as Codex's own client does.
        "prompt_cache_key": session.map(|session| session.to_string()),
        "include": ["reasoning.encrypted_content"],
        "store": false,
        "stream": true,
    }))
}

/// Whether content says nothing.
fn empty(content: &Content) -> bool {
    match content {
        Content::Text(text) => text.is_empty(),
        Content::Parts(parts) => parts.is_empty(),
    }
}

/// Content as the parts of a Responses message, with its text as parts of the `text` type.
fn parts(content: &Content, text: &str) -> Vec<Value> {
    match content {
        Content::Text(said) => vec![json!({"type": text, "text": said})],
        Content::Parts(parts) => (parts.iter())
            .map(|part| match part {
                ContentPart::Text { text: said, .. } => json!({"type": text, "text": said}),
                ContentPart::ImageUrl { image_url, .. } => json!({"type": "input_image", "image_url": image_url.url,
                    "detail": image_url.detail.as_ref().map_or("auto", |detail| detail.as_str())}),
                ContentPart::Refusal { refusal, .. } => json!({"type": "refusal", "refusal": refusal}),
                other => json!(other),
            })
            .collect(),
    }
}

/// An object without its null members.
fn compact(mut value: Value) -> Value {
    if let Value::Object(members) = &mut value {
        members.retain(|_, member| !member.is_null());
    }
    value
}

/// What a stream of Responses events remembers to make chat completion chunks of them.
#[derive(Default)]
struct Translation {
    id: String,
    created: u64,
    model: String,
    /// The output index of each tool call, by the call's index among the calls.
    calls: Vec<Value>,
    choices: Choices,
}

impl Translation {
    /// The chunk that an event makes, if any; an error for a response that failed.
    fn chunk(&mut self, event: &Value) -> Result<Option<ChatCompletionChunk>, Error> {
        let item = &event["item"];
        let mut finish = Value::Null;
        let mut usage = Value::Null;
        let delta = match event["type"].as_str().unwrap_or_default() {
            "response.created" => {
                let response = &event["response"];
                let text = |name: &str| response[name].as_str().unwrap_or_default().to_owned();
                (self.id, self.created, self.model) = (
                    text("id"),
                    response["created_at"].as_u64().unwrap_or_default(),
                    text("model"),
                );
                json!({"role": "assistant"})
            }
            "response.output_text.delta" => json!({"content": event["delta"]}),
            "response.refusal.delta" => json!({"refusal": event["delta"]}),
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                json!({"reasoning": event["delta"]})
            }
            // The parts of a summary are paragraphs.
            "response.reasoning_summary_part.added" if event["summary_index"].as_u64() > Some(0) => {
                json!({"reasoning": "\n\n"})
            }
            "response.output_item.added" if item["type"] == "function_call" || item["type"] == "custom_tool_call" => {
                self.calls.push(event["output_index"].clone());
                let call = match item["type"] == "function_call" {
                    true => {
                        json!({"type": "function", "function": {"name": item["name"], "arguments": item["arguments"]}})
                    }
                    false => json!({"type": "custom", "custom": {"name": item["name"], "input": item["input"]}}),
                };
                let mut call = compact(call);
                call["index"] = json!(self.calls.len() - 1);
                call["id"] = item["call_id"].clone();
                json!({"tool_calls": [call]})
            }
            kind @ ("response.function_call_arguments.delta" | "response.custom_tool_call_input.delta") => {
                let index = self.calls.iter().position(|at| *at == event["output_index"]);
                let mut piece = match kind.contains("function") {
                    true => json!({"function": {"arguments": event["delta"]}}),
                    false => json!({"custom": {"input": event["delta"]}}),
                };
                piece["index"] = json!(index);
                json!({"tool_calls": [piece]})
            }
            // Encrypted reasoning, which goes back with the next turn.
            "response.output_item.done" if item["type"] == "reasoning" && item["encrypted_content"].is_string() => {
                json!({"reasoning_details": [{"type": ENCRYPTED, "data": item["encrypted_content"],
                    "id": item["id"], "format": "openai-responses-v1"}]})
            }
            "response.completed" | "response.incomplete" => {
                let response = &event["response"];
                finish = json!(match response["incomplete_details"]["reason"].as_str() {
                    Some("max_output_tokens") => "length",
                    Some(reason) => reason,
                    None => "stop",
                });
                let tokens = &response["usage"];
                if tokens.is_object() {
                    usage = compact(json!({"prompt_tokens": tokens["input_tokens"],
                        "completion_tokens": tokens["output_tokens"], "total_tokens": tokens["total_tokens"],
                        "prompt_tokens_details": tokens["input_tokens_details"],
                        "completion_tokens_details": tokens["output_tokens_details"]}));
                }
                json!({})
            }
            // The response echoes the request's tools, whose words must not read as a refusal.
            "response.failed" => {
                return Err(crate::error::reported(
                    event["response"]["error"].to_string().as_bytes(),
                ));
            }
            _ => return Ok(None),
        };
        let chunk = json!({"id": self.id, "object": "chat.completion.chunk", "created": self.created,
            "model": self.model, "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
            "usage": usage});
        let mut chunk: ChatCompletionChunk = serde_json::from_value(chunk).map_err(Error::Decode)?;
        chunk.normalize(&mut self.choices);
        Ok(Some(chunk))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slopfarm_types::FinishReason;

    #[test]
    fn a_chat_becomes_a_responses_request() {
        let chat: ChatRequest = serde_json::from_value(json!({"model": "gpt-6-sol", "messages": [
            {"role": "system", "content": "Be brief."},
            {"role": "user", "content": [{"type": "text", "text": "What is this?"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}]},
            {"role": "assistant", "content": "", "reasoning_details": [
                {"type": "reasoning.summary", "summary": "Looked."},
                {"type": "reasoning.encrypted", "data": "blob", "id": "rs_1"}],
             "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "look", "arguments": "{}"}},
                {"id": "call_2", "type": "custom", "custom": {"name": "patch", "input": "*** Begin"}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "a cat"},
            {"role": "tool", "tool_call_id": "call_2", "content": [{"type": "text", "text": "done"}]},
        ], "tools": [
            {"type": "function", "function": {"name": "look", "parameters": {"type": "object"}}},
            {"type": "custom", "custom": {"name": "patch", "format": {"type": "grammar",
                "grammar": {"syntax": "lark", "definition": "start: /.+/"}}}},
        ], "tool_choice": {"type": "function", "function": {"name": "look"}}, "reasoning_effort": "high",
           "max_completion_tokens": 100, "verbosity": "low",
           "response_format": {"type": "json_schema", "json_schema": {"name": "a", "schema": {"type": "object"}}}}))
        .unwrap();
        assert_eq!(
            request(&chat, chat.session()),
            json!({"model": "gpt-6-sol", "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Be brief."}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "What is this?"},
                    {"type": "input_image", "image_url": "data:image/png;base64,AAAA", "detail": "auto"}]},
                {"type": "reasoning", "summary": [], "encrypted_content": "blob"},
                {"type": "function_call", "call_id": "call_1", "name": "look", "arguments": "{}"},
                {"type": "custom_tool_call", "call_id": "call_2", "name": "patch", "input": "*** Begin"},
                {"type": "function_call_output", "call_id": "call_1", "output": "a cat"},
                {"type": "custom_tool_call_output", "call_id": "call_2",
                    "output": [{"type": "input_text", "text": "done"}]},
            ], "tools": [
                {"type": "function", "name": "look", "parameters": {"type": "object"}, "strict": false},
                {"type": "custom", "name": "patch", "format": {"type": "grammar", "syntax": "lark", "definition": "start: /.+/"}},
            ], "tool_choice": {"type": "function", "name": "look"},
               "reasoning": {"effort": "high", "summary": "auto"},
               "text": {"verbosity": "low", "format": {"type": "json_schema", "name": "a", "schema": {"type": "object"}}},
               "max_output_tokens": 100, "prompt_cache_key": chat.session().unwrap().to_string(),
               "include": ["reasoning.encrypted_content"],
               "store": false, "stream": true})
        );
        let toolless: ChatRequest = serde_json::from_value(json!({"model": "m", "messages": [],
            "tools": [], "tool_choice": "required", "parallel_tool_calls": true}))
        .unwrap();
        let sent = request(&toolless, None);
        assert_eq!(
            (&sent["tool_choice"], &sent["parallel_tool_calls"]),
            (&Value::Null, &Value::Null)
        );
    }

    #[test]
    fn events_become_chunks() {
        let mut translation = Translation::default();
        let events = [
            json!({"type": "response.created", "response": {"id": "resp_1", "created_at": 7, "model": "gpt-6-sol"}}),
            json!({"type": "response.in_progress"}),
            json!({"type": "response.reasoning_summary_text.delta", "delta": "Hm."}),
            json!({"type": "response.reasoning_summary_part.added", "summary_index": 1}),
            json!({"type": "response.output_item.done", "output_index": 0,
                "item": {"type": "reasoning", "id": "rs_1", "encrypted_content": "blob"}}),
            json!({"type": "response.output_text.delta", "delta": "Hi"}),
            json!({"type": "response.output_item.added", "output_index": 2,
                "item": {"type": "function_call", "call_id": "call_1", "name": "look", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 2, "delta": "{}"}),
            json!({"type": "response.completed", "response": {"usage": {"input_tokens": 10,
                "input_tokens_details": {"cached_tokens": 4}, "output_tokens": 5,
                "output_tokens_details": {"reasoning_tokens": 2}, "total_tokens": 15}}}),
        ];
        let chunks: Vec<_> = (events.iter())
            .filter_map(|event| translation.chunk(event).unwrap())
            .collect();
        let deltas: Vec<_> = chunks.iter().map(|c| json!(c.choices[0].delta)).collect();
        assert_eq!(
            deltas,
            [
                json!({"role": "assistant"}),
                json!({"reasoning": "Hm.", "reasoning_content": "Hm."}),
                json!({"reasoning": "\n\n", "reasoning_content": "\n\n"}),
                json!({"reasoning_details": [{"type": "reasoning.encrypted", "data": "blob", "id": "rs_1",
                    "format": "openai-responses-v1"}]}),
                json!({"content": "Hi"}),
                json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                    "function": {"name": "look", "arguments": ""}}]}),
                json!({"tool_calls": [{"index": 0, "function": {"arguments": "{}"}}]}),
                json!({}),
            ]
        );
        let last = chunks.last().unwrap();
        assert_eq!(
            (last.id.as_str(), last.created, last.model.as_str()),
            ("resp_1", 7, "gpt-6-sol")
        );
        assert_eq!(last.choices[0].finish_reason, Some(FinishReason::ToolCalls));
        let usage = last.usage.as_ref().unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (10, 5));
        assert_eq!(usage.prompt_tokens_details.as_ref().unwrap().cached_tokens, Some(4));
        assert_eq!(
            usage.completion_tokens_details.as_ref().unwrap().reasoning_tokens,
            Some(2)
        );

        let mut cut = Translation::default();
        let incomplete = json!({"type": "response.incomplete",
            "response": {"incomplete_details": {"reason": "max_output_tokens"}, "usage": {}}});
        let chunk = cut.chunk(&incomplete).unwrap().unwrap();
        assert_eq!(chunk.choices[0].finish_reason, Some(FinishReason::Length));
        let failed = json!({"type": "response.failed", "response": {
            "tools": [{"type": "function", "name": "compact", "description": "Use when the context window is full."}],
            "error": {"code": "server_error", "message": "Something broke."}}});
        assert!(matches!(cut.chunk(&failed), Err(Error::Reported(body)) if body.message == "Something broke."));
    }
}
