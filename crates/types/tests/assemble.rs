//! A stream cut into small pieces assembles back into the whole answer.

mod common;

use serde_json::Value;
use slopfarm_types::*;

use common::strip_nulls;

/// Pieces of at most three characters.
fn pieces(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars.chunks(3).map(|c| c.iter().collect()).collect()
}

/// The chunks a provider might stream for a whole answer: text a few characters at a
/// time, tool calls in parts, the head of the answer repeated in every chunk.
fn explode(answer: &ChatCompletion) -> Vec<ChatCompletionChunk> {
    let whole = ChatRequest::into_chunk(answer.clone());
    let head = ChatCompletionChunk {
        choices: Vec::new(),
        usage: None,
        ..whole.clone()
    };
    let chunk = |choice: ChunkChoice| ChatCompletionChunk {
        choices: vec![choice],
        ..head.clone()
    };
    let mut chunks = Vec::new();
    for choice in whole.choices {
        let delta = choice.delta;
        // MiniMax repeats the name in every chunk.
        let name = delta.name.clone();
        let piece = |delta: Delta| ChunkChoice {
            index: choice.index,
            delta: Delta {
                name: name.clone(),
                ..delta
            },
            finish_reason: None,
            logprobs: None,
            extra: Extra::new(),
        };
        chunks.push(chunk(piece(Delta {
            role: delta.role.clone(),
            extra: delta.extra.clone(),
            ..Delta::default()
        })));
        for text in pieces(delta.content.as_deref().unwrap_or_default()) {
            chunks.push(chunk(piece(Delta {
                content: Some(text),
                ..Delta::default()
            })));
        }
        for text in pieces(delta.refusal.as_deref().unwrap_or_default()) {
            chunks.push(chunk(piece(Delta {
                refusal: Some(text),
                ..Delta::default()
            })));
        }
        for call in delta.tool_calls.into_iter().flatten() {
            let mut first = call.clone();
            let arguments = first
                .function
                .as_mut()
                .and_then(|f| f.arguments.take())
                .unwrap_or_default();
            chunks.push(chunk(piece(Delta {
                tool_calls: Some(vec![first]),
                ..Delta::default()
            })));
            for text in pieces(&arguments) {
                let more = ToolCallDelta {
                    index: call.index,
                    function: Some(FunctionCallDelta {
                        arguments: Some(text),
                        ..FunctionCallDelta::default()
                    }),
                    ..ToolCallDelta::default()
                };
                chunks.push(chunk(piece(Delta {
                    tool_calls: Some(vec![more]),
                    ..Delta::default()
                })));
            }
        }
        let rest = Delta {
            audio: delta.audio,
            function_call: delta.function_call,
            ..Delta::default()
        };
        chunks.push(chunk(ChunkChoice {
            finish_reason: choice.finish_reason,
            logprobs: choice.logprobs,
            extra: choice.extra,
            ..piece(rest)
        }));
    }
    chunks.push(ChatCompletionChunk {
        usage: whole.usage,
        ..head
    });
    chunks
}

#[test]
fn streams_assemble_into_the_whole_answer() {
    let samples: Vec<Value> = serde_json::from_str(include_str!("openapi/chat_response.json")).unwrap();
    let mut answers: Vec<ChatCompletion> = samples
        .into_iter()
        .map(|s| serde_json::from_value(s).unwrap())
        .collect();
    answers.push(
        serde_json::from_value(serde_json::json!({
            "id": "x", "object": "chat.completion", "created": 7, "model": "m", "provider": "OpenAI",
            "choices": [
                {"index": 0, "finish_reason": "tool_calls", "message": {"role": "assistant", "content": "Grüße 🐖 — let me look.",
                 "reasoning": "The user greets me; a tool helps.", "tool_calls": [
                    {"id": "a", "type": "function", "function": {"name": "weather", "arguments": "{\"city\":\"Berlin\"}"}},
                    {"id": "b", "type": "function", "function": {"name": "time", "arguments": "{}"}}]}},
                {"index": 1, "finish_reason": "stop", "message": {"role": "assistant", "content": "Second choice", "name": "MiniMax AI"}}
            ],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}
        }))
        .unwrap(),
    );
    for (i, answer) in answers.iter().enumerate() {
        let mut assembled = None;
        for chunk in explode(answer) {
            ChatRequest::accumulate(&mut assembled, chunk);
        }
        let assembled = assembled.unwrap();
        assert_eq!(
            strip_nulls(serde_json::to_value(&assembled).unwrap()),
            strip_nulls(serde_json::to_value(answer).unwrap()),
            "answer #{i}"
        );
    }
}

#[test]
fn text_completion_streams_keep_each_choice_and_its_logprobs_once() {
    let chunk = |index: u32, text: &str| -> Completion {
        serde_json::from_value(serde_json::json!({
            "id": "c", "object": "text_completion", "created": 1, "model": "m",
            "choices": [{"index": index, "text": text, "finish_reason": null,
                "logprobs": {"tokens": [text], "token_logprobs": [-0.5], "text_offset": [0]}}]
        }))
        .unwrap()
    };
    // The first chunk names no answer and no model; a later one does.
    let mut first = chunk(0, "Hel");
    first.id.clear();
    first.model.clear();
    let mut whole = None;
    for piece in [first, chunk(1, "Bye"), chunk(0, "lo")] {
        CompletionRequest::accumulate(&mut whole, piece);
    }
    let whole = whole.unwrap();
    assert_eq!((whole.id.as_str(), whole.model.as_str()), ("c", "m"));
    let choices: Vec<_> = whole
        .choices
        .into_iter()
        .map(|c| (c.text, c.logprobs.unwrap().tokens.unwrap()))
        .collect();
    assert_eq!(
        choices,
        [
            ("Hello".to_owned(), vec!["Hel".to_owned(), "lo".to_owned()]),
            ("Bye".to_owned(), vec!["Bye".to_owned()])
        ]
    );
}
