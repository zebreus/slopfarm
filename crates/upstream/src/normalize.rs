//! Answers in the shape the OpenAI API promises, whatever the provider sent.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use slopfarm_types::{
    ChatCompletion, ChatCompletionChunk, Completion, Decision, Extra, FinishReason, FunctionCall, ToolCall, Usage,
    Value,
};

use crate::price::{GO_ALLOWANCE, GO_PRICE};

/// An answer that can be brought into the OpenAI shape. Streams keep a state across
/// their chunks.
pub trait Normalize: Sized {
    type State: Default + Send + Unpin;

    fn normalize(&mut self, state: &mut Self::State);
}

/// What a stream remembers about its choices.
#[derive(Debug, Default)]
pub struct Choices {
    /// The IDs of the tool calls of each choice, by index.
    ids: HashMap<u32, Vec<String>>,
    /// The choices that finished.
    finished: HashSet<u32>,
}

impl Normalize for ChatCompletionChunk {
    type State = Choices;

    fn normalize(&mut self, state: &mut Choices) {
        // A choice ends with its finish; OpenRouter repeats it in its usage chunk.
        self.choices.retain(|choice| !state.finished.contains(&choice.index));
        // Groq has sent usage in a vendor field.
        if self.usage.is_none()
            && let Some(usage) = self.extra.get("x_groq").and_then(|x| x.get("usage"))
        {
            self.usage = serde_json::from_value::<Usage>(usage.clone()).ok();
        }
        if let Some(usage) = &mut self.usage {
            normalize_usage(usage);
        }
        for choice in &mut self.choices {
            mirror_reasoning(&mut choice.delta.extra);
            let ids = state.ids.entry(choice.index).or_default();
            for call in choice.delta.tool_calls.iter_mut().flatten() {
                let named = call
                    .function
                    .as_ref()
                    .and_then(|f| f.name.as_deref())
                    .is_some_and(|n| !n.is_empty());
                let known = call
                    .id
                    .as_deref()
                    .filter(|id| !id.is_empty())
                    .map(|id| ids.iter().position(|k| k == id));
                let index = match (known, call.index) {
                    // A call that the stream already started, by ID, which OpenAI
                    // sends only with the first piece.
                    (Some(Some(at)), _) => {
                        call.id = None;
                        at
                    }
                    // A new call with a new ID.
                    (Some(None), _) => new_call(ids, call.id.clone().unwrap_or_default()),
                    (None, Some(index)) if (index as usize) < ids.len() => index as usize,
                    // A new call without ID: a name without a known index, or the first.
                    (None, _) if named || ids.is_empty() => new_call(ids, call.id.insert(generated_id()).clone()),
                    // A piece of the latest call from a provider that leaves out the index.
                    (None, _) => ids.len() - 1,
                };
                if index + 1 == ids.len() && call.id.is_some() && call.kind.is_none() && call.custom.is_none() {
                    call.kind = Some("function".into());
                }
                call.index = Some(index as u32);
            }
            let called = !ids.is_empty();
            normalize_finish(&mut choice.finish_reason, called);
        }
        let finished = self
            .choices
            .iter()
            .filter(|c| c.finish_reason.is_some())
            .map(|c| c.index);
        state.finished.extend(finished);
    }
}

fn new_call(ids: &mut Vec<String>, id: String) -> usize {
    ids.push(id);
    ids.len() - 1
}

impl Normalize for ChatCompletion {
    type State = ();

    fn normalize(&mut self, (): &mut ()) {
        if let Some(usage) = &mut self.usage {
            normalize_usage(usage);
        }
        for choice in &mut self.choices {
            let message = &mut choice.message;
            mirror_reasoning(&mut message.extra);
            for call in message.tool_calls.iter_mut().flatten() {
                match call {
                    ToolCall::Function { id, .. } | ToolCall::Custom { id, .. } if id.is_empty() => {
                        *id = generated_id()
                    }
                    // A call without `type`, which some providers leave out.
                    ToolCall::Other(Value::Object(fields)) if fields.contains_key("function") => {
                        let Ok(mut function) = FunctionCall::deserialize(&fields["function"]) else {
                            continue;
                        };
                        function.extra.retain(|_, v| !v.is_null());
                        let mut extra = std::mem::take(fields);
                        extra.retain(|k, v| !v.is_null() && !["function", "type"].contains(&k.as_str()));
                        let id = match extra.remove("id") {
                            Some(Value::String(id)) if !id.is_empty() => id,
                            _ => generated_id(),
                        };
                        *call = ToolCall::Function { id, function, extra };
                    }
                    _ => {}
                }
            }
            let called = message.tool_calls.as_ref().is_some_and(|calls| !calls.is_empty());
            normalize_finish(&mut choice.finish_reason, called);
        }
    }
}

/// Decisions come in one shape.
impl Normalize for Decision {
    type State = ();

    fn normalize(&mut self, (): &mut ()) {}
}

impl Normalize for Completion {
    type State = ();

    fn normalize(&mut self, (): &mut ()) {
        if let Some(usage) = &mut self.usage {
            normalize_usage(usage);
        }
        for choice in &mut self.choices {
            normalize_finish(&mut choice.finish_reason, false);
        }
    }
}

/// Puts cached prompt tokens where OpenAI reports them: Together has sent them flat as
/// `cached_tokens`, DeepSeek as `prompt_cache_hit_tokens`. Ablitron reports cache writes
/// as `created_cache_tokens` (seen live on 2026-12-07). A request that OpenCode Go's
/// subscription covers costs its share of the subscription, which OpenCode reports as
/// `opencode.allowance`, with a `cost` of 0.
fn normalize_usage(usage: &mut Usage) {
    if let Some(opencode) = usage.extra.get("opencode")
        && opencode["billing_source"] == "go"
        && let Some(allowance) = opencode["allowance"].as_f64()
    {
        usage.cost = Some(allowance * GO_PRICE / GO_ALLOWANCE);
    }
    let details = usage.prompt_tokens_details.get_or_insert_default();
    if details.cached_tokens.is_none() {
        details.cached_tokens = ["cached_tokens", "prompt_cache_hit_tokens"]
            .iter()
            .find_map(|key| usage.extra.get(*key).and_then(Value::as_u64));
    }
    if let Some(written) = details.extra.remove("created_cache_tokens") {
        details.cache_write_tokens = details.cache_write_tokens.or(written.as_u64());
    }
    if *details == Default::default() {
        usage.prompt_tokens_details = None;
    }
}

/// Maps the finish reasons of other APIs to OpenAI's. A choice that called tools
/// finishes with `tool_calls`, as clients that loop on tool calls expect. A refusal or a
/// content filter becomes `content_filter`: Anthropic's `refusal`, Z.ai's `sensitive`,
/// and Gemini's, also as `content_filter: OTHER` from its OpenAI compatibility.
fn normalize_finish(reason: &mut Option<FinishReason>, called_tools: bool) {
    let Some(current) = reason else { return };
    let normal = match current.as_str() {
        "end_turn" | "eos" | "eos_token" | "stop_sequence" | "STOP" | "complete" => FinishReason::Stop,
        "max_tokens" | "MAX_TOKENS" | "model_length" | "length_limit" => FinishReason::Length,
        "tool_use" | "TOOL_CALLS" => FinishReason::ToolCalls,
        "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "SPII" | "content_filtered" | "refusal"
        | "sensitive" => FinishReason::ContentFilter,
        filter if filter.starts_with("content_filter") => FinishReason::ContentFilter,
        _ => current.clone(),
    };
    *reason = Some(match normal {
        FinishReason::Stop if called_tools => FinishReason::ToolCalls,
        normal => normal,
    });
}

/// Reasoning comes as `reasoning` from some providers and as `reasoning_content` from
/// others; clients read one or the other, so both get it. A field that is `null` is
/// missing.
fn mirror_reasoning(extra: &mut Extra) {
    let field = |name| extra.get(name).filter(|value| !value.is_null());
    match (field("reasoning"), field("reasoning_content")) {
        (Some(Value::String(text)), None) => {
            let text = text.clone();
            extra.insert("reasoning_content".into(), text.into());
        }
        (None, Some(Value::String(text))) => {
            let text = text.clone();
            extra.insert("reasoning".into(), text.into());
        }
        _ => {}
    }
}

/// A tool call ID for a provider that left it out.
fn generated_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("call_{nanos:x}{:x}", NEXT.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use slopfarm_types::{ChatRequest, Streamed};

    fn normalized_stream(chunks: Vec<Value>) -> Vec<ChatCompletionChunk> {
        let mut state = Choices::default();
        chunks
            .into_iter()
            .map(|c| {
                let mut chunk: ChatCompletionChunk = serde_json::from_value(c).unwrap();
                chunk.normalize(&mut state);
                chunk
            })
            .collect()
    }

    fn calls(chunk: &ChatCompletionChunk) -> Vec<(Option<u32>, Option<String>, Option<String>)> {
        chunk.choices[0]
            .delta
            .tool_calls
            .iter()
            .flatten()
            .map(|c| (c.index, c.id.clone(), c.kind.clone()))
            .collect()
    }

    #[test]
    fn tool_calls_without_index_get_one() {
        let chunks = normalized_stream(vec![
            json!({"id": "x", "choices": [{"index": 0, "delta": {"tool_calls": [
                {"id": "a", "function": {"name": "f", "arguments": "{"}},
                {"id": "b", "function": {"name": "g", "arguments": "{}"}}]}}]}),
            json!({"id": "x", "choices": [{"index": 0, "delta": {"tool_calls": [{"function": {"arguments": "}"}}]}}]}),
            json!({"id": "x", "choices": [{"index": 0, "delta": {"tool_calls": [{"function": {"name": "h", "arguments": "{}"}}]}, "finish_reason": "stop"}]}),
        ]);
        assert_eq!(
            calls(&chunks[0]),
            [
                (Some(0), Some("a".into()), Some("function".into())),
                (Some(1), Some("b".into()), Some("function".into()))
            ]
        );
        assert_eq!(calls(&chunks[1]), [(Some(1), None, None)], "a piece of the latest call");
        let third = calls(&chunks[2]);
        assert_eq!(third[0].0, Some(2));
        assert!(
            third[0].1.as_deref().unwrap().starts_with("call_"),
            "a new call gets an ID"
        );
        assert_eq!(chunks[2].choices[0].finish_reason, Some(FinishReason::ToolCalls));
    }

    #[test]
    fn a_repeated_finish_is_dropped() {
        let chunks = normalized_stream(vec![
            json!({"id": "x", "choices": [{"index": 0, "delta": {"content": "hi"}}, {"index": 1, "delta": {"content": "ho"}}]}),
            json!({"id": "x", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}, {"index": 1, "delta": {}, "finish_reason": "stop"}]}),
            json!({"id": "x", "choices": [{"index": 0, "delta": {"content": "", "role": "assistant"}, "finish_reason": "stop", "native_finish_reason": "stop"}], "usage": {"prompt_tokens": 1}}),
        ]);
        assert_eq!(chunks[1].choices.len(), 2, "the first finish of each choice stays");
        assert!(chunks[2].choices.is_empty(), "OpenRouter's repetition goes");
        assert!(chunks[2].usage.is_some(), "the usage stays");
    }

    #[test]
    fn a_repeated_call_id_is_sent_once() {
        let chunks = normalized_stream(vec![
            json!({"id": "x", "choices": [{"index": 0, "delta": {"tool_calls": [{"id": "a", "function": {"name": "f", "arguments": "{"}}]}}]}),
            json!({"id": "x", "choices": [{"index": 0, "delta": {"tool_calls": [{"id": "a", "function": {"arguments": "}"}}]}}]}),
        ]);
        assert_eq!(calls(&chunks[1]), [(Some(0), None, None)]);
        let mut whole = None;
        for chunk in chunks {
            ChatRequest::accumulate(&mut whole, chunk);
        }
        let message = &whole.unwrap().choices[0].message;
        assert_eq!(
            serde_json::to_value(message.tool_calls.as_ref().unwrap()).unwrap()[0]["id"],
            "a"
        );
    }

    #[test]
    fn well_formed_tool_calls_stay_as_they_are() {
        let chunks = normalized_stream(vec![
            json!({"id": "x", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "a", "type": "function", "function": {"name": "f", "arguments": ""}}]}}]}),
            json!({"id": "x", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 1, "id": "b", "type": "function", "function": {"name": "g", "arguments": ""}}]}}]}),
            json!({"id": "x", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{}"}}]}}]}),
            json!({"id": "x", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 1, "function": {"arguments": "{}"}}]}, "finish_reason": "tool_calls"}]}),
        ]);
        let indices: Vec<_> = chunks.iter().map(|c| calls(c)[0].0).collect();
        assert_eq!(indices, [Some(0), Some(1), Some(0), Some(1)]);
    }

    #[test]
    fn finish_reasons_usage_and_reasoning() {
        let chunks = normalized_stream(vec![
            json!({"id": "x", "choices": [{"index": 0, "delta": {"reasoning": "hmm"}, "finish_reason": "end_turn"}],
                   "x_groq": {"usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}}}),
            json!({"id": "x", "choices": [{"index": 1, "delta": {"reasoning_content": "so", "reasoning": null}, "finish_reason": "MAX_TOKENS"}]}),
        ]);
        assert_eq!(chunks[0].choices[0].finish_reason, Some(FinishReason::Stop));
        assert_eq!(chunks[0].usage.as_ref().unwrap().total_tokens, 3);
        assert_eq!(chunks[0].choices[0].delta.extra["reasoning_content"], "hmm");
        assert_eq!(chunks[1].choices[0].finish_reason, Some(FinishReason::Length));
        assert_eq!(chunks[1].choices[0].delta.extra["reasoning"], "so");
    }

    #[test]
    fn refusals_and_filters_finish_as_content_filter() {
        for reason in [
            "refusal",
            "sensitive",
            "content_filter: OTHER",
            "SAFETY",
            "content_filter",
        ] {
            let choice = json!({"index": 0, "message": {"role": "assistant", "content": ""}, "finish_reason": reason});
            let mut answer: ChatCompletion = serde_json::from_value(json!({"id": "x", "choices": [choice]})).unwrap();
            answer.normalize(&mut ());
            assert_eq!(
                answer.choices[0].finish_reason,
                Some(FinishReason::ContentFilter),
                "{reason}"
            );
        }
    }

    #[test]
    fn cached_tokens_move_to_their_place() {
        for usage in [
            json!({"prompt_tokens": 9, "cached_tokens": 4}),
            json!({"prompt_tokens": 9, "prompt_cache_hit_tokens": 4}),
        ] {
            let mut answer: ChatCompletion =
                serde_json::from_value(json!({"id": "x", "choices": [], "usage": usage})).unwrap();
            answer.normalize(&mut ());
            assert_eq!(
                answer.usage.unwrap().prompt_tokens_details.unwrap().cached_tokens,
                Some(4)
            );
        }
        let usage = json!({"prompt_tokens": 9, "prompt_tokens_details": {"created_cache_tokens": 5}});
        let mut written: ChatCompletion =
            serde_json::from_value(json!({"id": "x", "choices": [], "usage": usage})).unwrap();
        written.normalize(&mut ());
        let details = written.usage.unwrap().prompt_tokens_details.unwrap();
        assert_eq!((details.cache_write_tokens, details.extra.len()), (Some(5), 0));
        let mut plain: ChatCompletion =
            serde_json::from_value(json!({"id": "x", "choices": [], "usage": {"prompt_tokens": 1}})).unwrap();
        plain.normalize(&mut ());
        assert!(
            plain.usage.unwrap().prompt_tokens_details.is_none(),
            "nothing added where nothing was"
        );
    }

    #[test]
    fn go_requests_cost_their_share_of_the_subscription() {
        let opencode = |source: &str| {
            let mut answer: ChatCompletion = serde_json::from_value(json!({"id": "x", "choices": [], "usage": {
                "prompt_tokens": 1, "cost": 0.25,
                "opencode": {"billing_source": source, "list_cost": 0.1107, "allowance": 0.4428}
            }}))
            .unwrap();
            answer.normalize(&mut ());
            answer.usage.unwrap().cost.unwrap()
        };
        assert!((opencode("go") - 0.4428 / 6.0).abs() < 1e-12);
        assert_eq!(opencode("balance"), 0.25, "money paid stays as reported");
    }

    #[test]
    fn whole_answers_get_ids_and_types() {
        let mut completion: ChatCompletion = serde_json::from_value(json!({
            "id": "x", "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": null,
                "tool_calls": [{"function": {"name": "f", "arguments": "{}"}, "extra_content": {"google": {}}},
                    {"id": "", "type": "function", "function": {"name": "g", "arguments": "{}"}}]}}]
        }))
        .unwrap();
        completion.normalize(&mut ());
        let calls = completion.choices[0].message.tool_calls.as_ref().unwrap();
        assert!(
            calls
                .iter()
                .all(|c| matches!(c, ToolCall::Function { id, .. } if id.starts_with("call_")))
        );
        // A call without `type` keeps what else it has, such as Gemini's thought signature.
        assert!(matches!(&calls[0], ToolCall::Function { extra, .. } if extra.contains_key("extra_content")));
        assert_eq!(completion.choices[0].finish_reason, Some(FinishReason::ToolCalls));
    }
}
