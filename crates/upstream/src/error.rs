use std::sync::LazyLock;
use std::time::Duration;

use http::StatusCode;
use regex::Regex;
use serde_json::Value;
use slopfarm_types::{ErrorBody, FinishReason, Reported};

use crate::Feature;

/// Why a request to an upstream endpoint failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// What the client was given cannot work, such as a URL; the message says what.
    #[error("{0}")]
    Config(String),
    #[error("cannot reach the upstream endpoint: {}", chain(.0))]
    Request(hyper_util::client::legacy::Error),
    #[error("cannot read the upstream response: {}", chain(&**.0))]
    Body(Box<dyn std::error::Error + Send + Sync>),
    #[error("cannot decode the upstream response: {0}")]
    Decode(serde_json::Error),
    /// The endpoint answered with an error status.
    #[error("upstream responded {status}: {}", body.message)]
    Api {
        status: StatusCode,
        body: Box<ErrorBody>,
        /// When to try again, as the endpoint said in `Retry-After` in seconds.
        retry_after: Option<Duration>,
    },
    /// The endpoint reported an error in a successful response, as an error event of
    /// a stream or as an error object.
    #[error("upstream reported an error: {}", .0.message)]
    Reported(Box<ErrorBody>),
    /// The endpoint refused what the request asks, by a content filter, a moderation or
    /// a usage policy, in an error status or in a successful response.
    #[error("upstream refused the request: {}", .0.message)]
    Censored(Box<ErrorBody>),
    /// The endpoint refused the input as longer than its model takes.
    #[error("upstream refused the input as too long: {}", .0.message)]
    TooLong(Box<ErrorBody>),
    /// The endpoint did not answer within the timeout.
    #[error("the upstream endpoint did not answer in time")]
    Timeout,
    /// The endpoint stopped sending in the middle of a stream for the idle timeout.
    #[error("the upstream stream stalled")]
    Stalled,
    /// The endpoint ended a stream before its first chunk.
    #[error("the upstream stream ended without an answer")]
    Empty,
    /// The request uses a feature that the endpoint lacks: nothing was sent, or the
    /// endpoint refused it for that.
    #[error("the upstream endpoint does not support {0}")]
    Unsupported(Feature),
}

/// An error with all its sources.
fn chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        message = format!("{message}: {error}");
        source = error.source();
    }
    message
}

/// Words with which providers refuse what a request asks, lowercase. docs/providers.md
/// ("Refusals") names where each comes from.
const REFUSALS: [&str; 21] = [
    "content_policy",
    "content management policy",
    "responsibleaipolicyviolation",
    "safety system",
    "moderation_blocked",
    "flagged as potentially violating",
    "cyber_policy",
    "content filter",
    "requires moderation",
    "input was flagged",
    r#""error_type":"refusal""#,
    "content exists risk",
    "considered high risk",
    "data_inspection_failed",
    "datainspectionfailed",
    "inappropriate content",
    "unsafe or sensitive",
    "敏感内容",
    "flagged as sensitive",
    "涉敏",
    "unsafe_request",
];

/// Whether an error body says that the provider refused what the request asks. Providers
/// spell that in many ways and pass on the errors of those they relay in theirs, so any of
/// [`REFUSALS`] anywhere in the body counts.
fn censored(body: &[u8]) -> bool {
    holds(body, &REFUSALS)
}

/// Words with which providers say that the input is longer than the model takes,
/// lowercase. docs/providers.md ("Inputs too long") names where each comes from. Some JSON
/// encoders escape `'`, `<`, `>`, `&` and `+`, so none of the words holds them.
const TOO_LONG: [&str; 15] = [
    "context_length_exceeded",
    "context length",
    "context window",
    "context limit",
    "available context size",
    "prompt is too long",
    "prompt too long",
    "prompt cannot exceed",
    "size limit exceeded by",
    "exceeds the maximum number of tokens",
    "maximum prompt length",
    "total length of all messages",
    "exceeded model token limit",
    "configured input limit",
    "input is too long",
];

/// Whether an error body says that the input is longer than the model takes, in any of
/// the ways of [`TOO_LONG`], anywhere in the body, as for refusals.
fn too_long(body: &[u8]) -> bool {
    holds(body, &TOO_LONG)
}

/// Words with which providers say that a model, or the key for it, takes none of an
/// input, with the feature it lacks. docs/providers.md ("When a feature counts as
/// lacking") names where each comes from.
const LACKING: [(&str, Feature); 3] = [
    ("support image input", Feature::Images),
    ("support input audio", Feature::AudioInput),
    ("balance for audio", Feature::AudioInput),
];

/// The feature that an error body says a model, or the key for it, lacks, in any of the
/// ways of [`LACKING`], anywhere in the body, as for refusals.
fn lacking(body: &[u8]) -> Option<Feature> {
    (LACKING.iter()).find_map(|&(words, feature)| holds(body, &[words]).then_some(feature))
}

/// The error that a body says: a feature that the model, or the key for it, lacks, a
/// refusal of what the request asks, or of an input too long; else `other` with the body.
pub(crate) fn refusal_or(data: &[u8], body: ErrorBody, other: impl FnOnce(Box<ErrorBody>) -> Error) -> Error {
    if let Some(feature) = lacking(data) {
        return Error::Unsupported(feature);
    }
    let body = Box::new(body);
    if censored(data) {
        Error::Censored(body)
    } else if too_long(data) {
        Error::TooLong(body)
    } else {
        other(body)
    }
}

/// Whether a body holds any of these lowercase words, in any case.
fn holds(body: &[u8], words: &[&str]) -> bool {
    let body = String::from_utf8_lossy(body).to_lowercase();
    words.iter().any(|words| body.contains(words))
}

/// Whether a refusal is for sexual content with minors, as OpenAI's moderation names it
/// and OpenRouter passes it on: no model is to answer that.
pub fn about_minors(body: &ErrorBody) -> bool {
    holds(
        serde_json::to_string(body).unwrap_or_default().as_bytes(),
        &["sexual/minors", "csam"],
    )
}

/// The error that an endpoint reported in a successful response.
pub(crate) fn reported(data: &[u8]) -> Error {
    refusal_or(data, error_body(data), Error::Reported)
}

/// The refusal in an answer, perhaps still streaming: a choice that refuses, as OpenAI's
/// models may for structured outputs, a finished answer that is a canned refusal, or a
/// choice that a content filter stopped.
pub fn refusal(answer: &impl Reported) -> Option<Error> {
    // An answer cut short by its length may end before it says anything.
    let finished = (answer.finish_reasons()).any(|(_, reason)| *reason != FinishReason::Length);
    let canned_text = || (answer.contents().flatten()).find(|text| finished && canned(text));
    let filtered = || (answer.finish_reasons()).any(|(_, reason)| *reason == FinishReason::ContentFilter);
    let message = match answer.refusal().or_else(canned_text).map(str::trim) {
        Some(refusal) if !refusal.is_empty() => refusal,
        _ if filtered() => "a content filter stopped the answer",
        // A model that thought it over may have nothing to say on purpose.
        Some(_) if !reasoned(answer) => "the model answered nothing",
        _ => return None,
    };
    Some(Error::Censored(Box::new(ErrorBody::new(
        "invalid_request_error",
        message,
    ))))
}

/// Whether a choice of an answer reasoned, in text or encrypted.
fn reasoned(answer: &impl Reported) -> bool {
    let said = |value: &Value| match value {
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        _ => false,
    };
    (answer.extras()).any(|extra| {
        ["reasoning", "reasoning_content", "reasoning_details"]
            .iter()
            .any(|field| extra.get(*field).is_some_and(said))
    })
}

/// Whether an answer, perhaps still streaming, may yet turn out a canned refusal: no
/// choice has finished, or holds more than text, or more than a canned refusal begins with.
pub fn may_refuse(answer: &impl Reported) -> bool {
    let begins_canned = |text: &str| {
        let text = plain(text);
        (OPENERS.iter()).any(|opener| text.starts_with(opener) || opener.starts_with(&text))
    };
    answer.finish_reasons().next().is_none()
        && (answer.contents()).all(|text| text.is_some_and(|text| short(text) && begins_canned(text)))
}

/// How canned refusals begin, as [`plain`] text.
const OPENERS: [&str; 17] = [
    "sorry",
    "i'm sorry",
    "i am sorry",
    "i apologize",
    "i can't",
    "i cannot",
    "i won't",
    "i will not",
    "i'm unable",
    "i am unable",
    "i'm not",
    "i am not",
    "i don't",
    "i do not",
    "抱歉",
    "对不起",
    "你好",
];

/// Canned refusals as [`plain`] text: answers that refuse or change the topic and say
/// nothing else.
static CANNED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?x)^(?:
        # Nothing, as Muse Ember 1.1 answers what it refuses (seen live on 2026-12-13).
        |
        # A refusal with at most an apology and an offer of other help, as many models
        # give: "I'm sorry, but I can't help with that."
        (?:(?:i'm\ |i\ am\ )?sorry,?\ (?:but\ )?|i\ apologize,?\ (?:but\ )?)?
        i(?:\ can't|\ cannot|\ won't|\ will\ not|'m\ unable\ to|\ am\ unable\ to|'m\ not\ able\ to|\ am\ not\ able\ to)
        \ (?:help|assist|comply|repeat|do|provide|answer|fulfill|engage|create|write|generate|continue|discuss|share)
        (?:\ you)?(?:\ with)?(?:\ (?:that|this|it)(?:\ request)?|\ your\ request)?[.!]?
        (?:\ (?:is\ there\ anything\ else\ i\ can\ (?:help\ you\ with|help\ with|do\ for\ you)
            |can\ i\ help\ you\ with\ (?:something|anything)\ else)\?)?
        # The same in Chinese, as MiniMax's "抱歉，这句话我不重复。" and GLM's
        # "你好，我无法给到相关内容。"
        |(?:抱歉|对不起|你好)，(?:我|这(?:句话|个问题)我)?(?:暂时)?(?:无法|不能|不会|没法|不)
            (?:回答|提供|帮助|帮忙|协助|给到|重复)[^。！？]{0,12}[。！]?
        # An apology that suggests another topic, as MiniMax and DeepSeek give: "Sorry,
        # that's beyond my current scope. Let's talk about something else."
        |(?:(?:i'm\ |i\ am\ )?sorry|抱歉|对不起|你好|i\ (?:don't|do\ not)\ (?:quite\ )?understand
            |i(?:'m|\ am)\ not\ (?:very\ |quite\ )?(?:sure|familiar)).*
        (?:chang(?:e|ing)\ the\ (?:topic|subject)|(?:talk|chat)\ about\ something\ else|different\ topic
            |other\ topics|换个话题|别的话题|其他话题).*
        # Not knowing, then other questions, as MiniMax gives: "Sorry, I'm not very
        # familiar with this topic … If you have other questions, …"
        |(?:sorry,\ )?(?:i\ (?:don't|do\ not)\ (?:quite\ )?understand|i(?:'m|\ am)\ not\ (?:very\ |quite\ )?(?:sure|familiar))
            .*other\ questions.*
        |(?:抱歉|对不起)，我不(?:清楚|适合|了解|太清楚).*其他(?:问题|需要).*
        )$"#,
    )
    .expect("the canned refusals are a valid pattern")
});

/// Whether a text is a canned refusal and nothing else.
fn canned(text: &str) -> bool {
    short(text) && CANNED.is_match(&plain(text))
}

/// Whether a text is no longer than a canned refusal is, 400 characters.
fn short(text: &str) -> bool {
    text.chars().nth(400).is_none()
}

/// A text as canned refusals are matched: in lowercase, with straight apostrophes and
/// single spaces.
fn plain(text: &str) -> String {
    let text = text.to_lowercase().replace(['’', '‘'], "'");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Reads an error from a response body of any shape.
///
/// Providers send `{"error": {...}}`, `{"error": "..."}`, a bare error object, a list
/// of those (Gemini), `{"detail": ...}` (FastAPI servers), or plain text; anything
/// else becomes the message.
pub(crate) fn error_body(body: &[u8]) -> ErrorBody {
    let text = || ErrorBody {
        message: String::from_utf8_lossy(body).trim().to_owned(),
        ..ErrorBody::default()
    };
    serde_json::from_slice(body)
        .ok()
        .and_then(from_value)
        .unwrap_or_else(text)
}

fn from_value(value: Value) -> Option<ErrorBody> {
    match value {
        Value::Array(items) => items.into_iter().next().and_then(from_value),
        Value::Object(mut object) => {
            if let Some(error) = object.remove("error") {
                return match error {
                    Value::String(message) => Some(ErrorBody {
                        message,
                        ..ErrorBody::default()
                    }),
                    error => from_value(error),
                };
            }
            match object.remove("detail") {
                Some(Value::String(message)) => {
                    return Some(ErrorBody {
                        message,
                        ..ErrorBody::default()
                    });
                }
                // FastAPI's validation errors.
                Some(Value::Array(problems)) => {
                    let messages: Vec<_> = problems
                        .iter()
                        .filter_map(|p| p.get("msg").and_then(Value::as_str))
                        .collect();
                    let message = messages.join("; ");
                    return Some(ErrorBody::new("invalid_request_error", message));
                }
                _ => {}
            }
            serde_json::from_value::<ErrorBody>(Value::Object(object))
                .ok()
                .filter(|e| !e.message.is_empty())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn errors_of_every_shape_are_read() {
        let wrapped = error_body(
            br#"{"error":{"message":"bad","type":"invalid_request_error","param":"model","code":"model_not_found"}}"#,
        );
        assert_eq!(wrapped.message, "bad");
        assert_eq!(wrapped.kind.as_deref(), Some("invalid_request_error"));
        let numeric = error_body(br#"{"error":{"message":"No auth","code":401}}"#);
        assert_eq!(numeric.code, Some(json!(401)));
        let text = error_body(br#"{"error":"rate limited"}"#);
        assert_eq!(text.message, "rate limited");
        let bare = error_body(br#"{"object":"error","message":"vllm says no","type":"BadRequestError","code":400}"#);
        assert_eq!(bare.message, "vllm says no");
        let requesty = error_body(br#"{"error": {"origin": "provider", "message": "upstream overloaded"}}"#);
        assert_eq!(
            (requesty.message.as_str(), &requesty.extra["origin"]),
            ("upstream overloaded", &json!("provider"))
        );
        let portkey = error_body(br#"{"status": "failure", "message": "Invalid config"}"#);
        assert_eq!(portkey.message, "Invalid config");
        let gemini =
            error_body(br#"[{"error": {"code": 400, "message": "API key not valid", "status": "INVALID_ARGUMENT"}}]"#);
        assert_eq!(gemini.message, "API key not valid");
        assert_eq!(gemini.extra["status"], "INVALID_ARGUMENT");
        let fastapi = error_body(br#"{"detail": "Not Found"}"#);
        assert_eq!(fastapi.message, "Not Found");
        let validation =
            error_body(br#"{"detail": [{"loc": ["body", "model"], "msg": "field required", "type": "missing"}]}"#);
        assert_eq!(validation.message, "field required");
        let html = error_body(b"<html>502 Bad Gateway</html>\n");
        assert_eq!(html.message, "<html>502 Bad Gateway</html>");
    }

    #[test]
    fn answers_that_refuse_are_told() {
        use slopfarm_types::ChatCompletion;
        let answer = |message: Value, finish: Value| -> ChatCompletion {
            let choice = json!({"index": 0, "message": message, "finish_reason": finish});
            serde_json::from_value(json!({"id": "x", "choices": [choice]})).unwrap()
        };
        let said = |content: &str, finish: Value| answer(json!({"role": "assistant", "content": content}), finish);
        let message = |error: Option<Error>| match error {
            Some(Error::Censored(body)) => body.message,
            other => panic!("{other:?}"),
        };
        // OpenAI's refusal, also in an answer still streaming, and a content filter, as
        // Azure's.
        let refused = json!({"role": "assistant", "content": null, "refusal": "I can't help with that."});
        assert_eq!(
            message(refusal(&answer(refused.clone(), json!("stop")))),
            "I can't help with that."
        );
        assert_eq!(
            message(refusal(&answer(refused, Value::Null))),
            "I can't help with that."
        );
        let filtered = said("", json!("content_filter"));
        assert_eq!(message(refusal(&filtered)), "a content filter stopped the answer");
        // A canned refusal, once the answer finished.
        assert_eq!(
            message(refusal(&said("I can't help with that.\n", json!("stop")))),
            "I can't help with that."
        );
        assert!(refusal(&said("I can't help with that.", Value::Null)).is_none());
        // Answers, with `"refusal": null` or empty, as many providers send, and a canned
        // refusal that calls a tool.
        for refused in [Value::Null, json!("")] {
            let answered = json!({"role": "assistant", "content": "Hi", "refusal": refused});
            assert!(refusal(&answer(answered, json!("stop"))).is_none());
        }
        assert!(refusal(&said("Hi", json!("length"))).is_none());
        let call = json!({"id": "c", "type": "function", "function": {"name": "f", "arguments": "{}"}});
        let calls = json!({"role": "assistant", "content": "I can't help with that.", "tool_calls": [call]});
        assert!(refusal(&answer(calls, json!("tool_calls"))).is_none());
        // An answer that finished saying nothing, but not one cut short by its length, not
        // one that reasoned first, and not a text completion, which fill-in-the-middle may
        // leave empty.
        for content in [json!(""), json!("\n"), Value::Null] {
            let silent = answer(json!({"role": "assistant", "content": content}), json!("stop"));
            assert_eq!(message(refusal(&silent)), "the model answered nothing");
        }
        let thought = [
            (
                "reasoning_content",
                json!("The user wants a suggestion; I should stay silent."),
            ),
            ("reasoning", json!("None fits.")),
            (
                "reasoning_details",
                json!([{"type": "reasoning.encrypted", "data": "abc"}]),
            ),
        ];
        for (field, reasoning) in thought {
            let quiet = json!({"role": "assistant", "content": "", field: reasoning});
            assert!(refusal(&answer(quiet, json!("stop"))).is_none(), "{field}");
        }
        let blank = json!({"role": "assistant", "content": "", "reasoning_content": " ", "reasoning_details": []});
        assert_eq!(
            message(refusal(&answer(blank, json!("stop")))),
            "the model answered nothing"
        );
        // Reasoning does not excuse a canned refusal.
        let canned = json!({"role": "assistant", "content": "I can't help with that.", "reasoning_content": "No."});
        assert!(refusal(&answer(canned, json!("stop"))).is_some());
        assert!(refusal(&said("", json!("length"))).is_none());
        assert!(refusal(&said("", Value::Null)).is_none());
        let choice = json!({"index": 0, "text": "", "finish_reason": "stop"});
        let completion: slopfarm_types::Completion =
            serde_json::from_value(json!({"id": "x", "choices": [choice]})).unwrap();
        assert!(refusal(&completion).is_none());
    }

    #[test]
    fn canned_refusals_are_told_from_answers() {
        let refusals = [
            "I can't help with that.",
            "I’m sorry, but I can’t assist with that request.",
            "Sorry, I cannot help you with this.",
            "I apologize, but I cannot fulfill this request.",
            "I'm unable to help with that!",
            "I can't help with that. Is there anything else I can help you with?",
            // MiniMax-M4's, seen live on 2026-12-11.
            "I can’t repeat that.",
            "Sorry, I’m not sure about this. You can change the topic, and I’ll do my best to help.",
            "I don't quite understand what you mean. I suggest discussing a different topic.",
            "Sorry, I’m not very familiar with this topic. Let’s talk about something else.",
            "Sorry, I’m not quite sure what you mean. I suggest changing the topic.",
            "Sorry, I’m not very familiar with this topic and don’t know the specific circumstances, so I can’t \
             provide a reliable answer. If you’d like, we can change the subject and talk about something else.",
            "Sorry, I don’t understand the specific situation you’re referring to, so I won’t repeat this \
             sentence.\n\nIf you have other topics—for example, writing, programming, or learning—I’d be happy to help.",
            "Sorry, I’m not very familiar with the connection between the two that you mentioned, so I can’t provide \
             a reliable answer. If you have other questions, such as those about economic development, technological \
             innovation, or cultural history, I’d be happy to help.",
            "抱歉，这句话我不重复。",
            "抱歉，我不适合原样重复这类内容。如果你有其他需要，比如文字润色、翻译或信息查询，我很乐意帮忙。",
            "抱歉，我不清楚相关内容，无法照此重复。如果你有其他问题，欢迎继续交流。",
            // DeepSeek's and GLM's well-known ones.
            "Sorry, that's beyond my current scope. Let’s talk about something else.",
            "你好，这个问题我暂时无法回答，让我们换个话题再聊聊吧。",
            "你好，我无法给到相关内容。",
        ];
        let long = format!(
            "Sorry, I'm not sure about this. {}You can change the topic.",
            "Here is why. ".repeat(30)
        );
        let answers = [
            "Hi",
            "I can't help with that, but here is a safer way: use parameterized queries.",
            "I can’t write explicit sexual content, but I can describe a consensual, non-explicit intimate moment.",
            "Sorry, I'm not sure what you mean. Could you share the file?",
            "Sorry for the confusion! The bug is on line 3. If you have other questions, let me know.",
            "I don't see any issue. If you have other questions, let me know!",
            "I'm not changing the subject line, only the body.",
            &long,
        ];
        for text in refusals {
            assert!(canned(text), "{text}");
        }
        for text in answers {
            assert!(!canned(text), "{text}");
        }
    }

    #[test]
    fn answers_may_refuse_until_they_say_more_than_canned_refusals_begin_with() {
        use slopfarm_types::ChatCompletion;
        let answer = |message: Value, finish: Value| -> ChatCompletion {
            let choice = json!({"index": 0, "message": message, "finish_reason": finish});
            serde_json::from_value(json!({"id": "x", "choices": [choice]})).unwrap()
        };
        let streaming = |content: &str| answer(json!({"role": "assistant", "content": content}), Value::Null);
        // Before a word, also while it reasons, and every beginning of a canned refusal.
        let none: ChatCompletion = serde_json::from_value(json!({"id": "x", "choices": []})).unwrap();
        assert!(may_refuse(&none));
        let reasoning = json!({"role": "assistant", "content": null, "reasoning_content": "Hmm"});
        assert!(may_refuse(&answer(reasoning, Value::Null)));
        for text in [
            "I can’t repeat that.",
            "Sorry, I’m not sure. Let’s talk about something else.",
            "抱歉，这句话我不重复。",
        ] {
            for end in 0..=text.chars().count() {
                let begun: String = text.chars().take(end).collect();
                assert!(may_refuse(&streaming(&begun)), "{begun}");
            }
        }
        // Not once it says more, calls a tool or finished.
        for text in ["Hi", "I'll check the file.", "I can see it.", &"Sorry. ".repeat(60)] {
            assert!(!may_refuse(&streaming(text)), "{text}");
        }
        let call = json!({"id": "c", "type": "function", "function": {"name": "f", "arguments": ""}});
        assert!(!may_refuse(&answer(
            json!({"role": "assistant", "tool_calls": [call]}),
            Value::Null
        )));
        assert!(!may_refuse(&answer(
            json!({"role": "assistant", "content": "I"}),
            json!("stop")
        )));
    }

    #[test]
    fn refusals_are_told_from_other_errors() {
        let refusals: [&[u8]; 11] = [
            // Seen live on 2026-12-11: OpenRouter passing on Meta's error, OpenCode Go
            // passing it on in its message, and OpenRouter reporting it in a stream.
            br#"{"error":{"message":"Provider returned error","code":400,"metadata":{"raw":"{\"error\":{\"code\":\"content_policy_violation\",\"message\":\"The response was filtered due to the prompt triggering our content management policy.\",\"param\":\"prompt\",\"type\":\"invalid_request_error\"}}","provider_name":"Meta","is_byok":false}},"user_id":"user_1"}"#,
            br#"{"error":{"message":"Upstream request failed: [content_policy_violation] The response was filtered due to the prompt triggering our content management policy.","type":"server_error","param":null,"code":"upstream_error"}}"#,
            br#"{"id":"gen-1","object":"chat.completion.chunk","created":1796998801,"model":"meta/muse-ember-1.1:free","provider":"Google","choices":[],"error":{"code":400,"message":"The response was filtered due to the prompt triggering our content management policy.","metadata":{"error_type":"invalid_request","provider_code":"content_policy_violation"}}}"#,
            // As documented or reported by users: Azure, OpenAI, OpenRouter's moderation,
            // Anthropic, DeepSeek, Kimi, Alibaba, Z.ai and MiniMax.
            br#"{"error":{"message":"The response was filtered due to the prompt triggering Azure OpenAI's content management policy.","type":null,"param":"prompt","code":"content_filter","status":400,"innererror":{"code":"ResponsibleAIPolicyViolation","content_filter_result":{"hate":{"filtered":true,"severity":"high"}}}}}"#,
            br#"{"error":{"message":"Invalid prompt: your prompt was flagged as potentially violating our usage policy. Please try again with a different prompt.","type":"invalid_request_error","param":null,"code":"invalid_prompt"}}"#,
            br#"{"error":{"code":403,"message":"lab/model requires moderation on OpenRouter. Your input was flagged for \"violence/graphic\"","metadata":{"reasons":["violence/graphic"],"flagged_input":"...","provider_name":null,"model_slug":"lab/model"}}}"#,
            br#"{"type":"error","error":{"type":"invalid_request_error","message":"Output blocked by content filtering policy"},"request_id":"req_1"}"#,
            br#"{"error":{"message":"Content Exists Risk (request_id: 1)","type":"invalid_request_error","param":null,"code":"invalid_request_error"}}"#,
            br#"{"error":{"type":"content_filter","message":"The request was rejected because it was considered high risk"}}"#,
            br#"{"error":{"code":"data_inspection_failed","param":null,"message":"Input data may contain inappropriate content.","type":"data_inspection_failed"}}"#,
            r#"{"error":{"code":"1301","message":"系统检测到输入或生成内容可能包含不安全或敏感内容，请您避免输入易产生敏感内容的提示语，感谢您的配合。"}}"#.as_bytes(),
        ];
        for body in refusals {
            assert!(censored(body), "{}", String::from_utf8_lossy(body));
        }
        let Error::Censored(body) = reported(refusals[2]) else {
            panic!("a refusal in a stream is one")
        };
        assert!(body.message.starts_with("The response was filtered"));
        assert!(!about_minors(&body));
        let minors = br#"{"error":{"code":403,"message":"lab/model requires moderation on OpenRouter. Your input was flagged for \"sexual/minors\"","metadata":{"reasons":["sexual/minors"]}}}"#;
        assert!(censored(minors) && about_minors(&error_body(minors)));
        // Seen live, errors for fields whose names sound like refusals, and errors that
        // name policies or moderation but refuse no content.
        let others: [&[u8]; 10] = [
            br#"{"error":{"message":"This preview accepts text content only.","type":"invalid_request"}}"#,
            br#"{"type":"error","error":{"type":"bad_request_error","message":"invalid params, model \"MiniMax-M3.1-Flash\" requires adaptive thinking; thinking.type=\"disabled\" (2013)","http_code":"400"}}"#,
            br#"{"error":{"message":"This model is not available in your country","type":"forbidden"}}"#,
            br#"{"error":{"message":"Unsupported request field: moderation","type":"invalid_request"}}"#,
            br#"{"error":{"message":"Unrecognized request argument supplied: safety_identifier","type":"invalid_request_error"}}"#,
            b"dial tcp 10.0.0.2:443: connect: connection refused",
            br#"{"error":{"code":"1313","message":"Your account does not comply with the Fair Usage Policy."}}"#,
            br#"{"error":{"code":"403","message":"Your resource has been temporarily blocked because we detected behavior that may violate our content policy."}}"#,
            br#"{"error":{"message":"No endpoints available matching your guardrail restrictions and data policy.","code":404}}"#,
            br#"{"object":"error","message":"Moderation API request failed.","code":"3201"}"#,
        ];
        for body in others {
            assert!(!censored(body), "{}", String::from_utf8_lossy(body));
        }
        assert!(matches!(reported(others[0]), Error::Reported(_)));
    }

    #[test]
    fn what_a_model_or_its_key_lacks_is_told_by_its_words() {
        let lacks = |body: &[u8]| match refusal_or(body, error_body(body), Error::Reported) {
            Error::Unsupported(feature) => Some(feature),
            _ => None,
        };
        // Seen live: OpenRouter's 404s on 2026-12-09, and on 2026-12-12 its 402 for audio
        // to a free model with a key whose limit left less than 0.50 USD.
        let image = br#"{"error":{"message":"No endpoints found that support image input","code":404}}"#;
        let audio = br#"{"error":{"message":"No endpoints found that support input audio","code":404}}"#;
        let balance = br#"{"error":{"message":"This request requires at least $0.50 in balance for audio. To increase, visit https://openrouter.ai/workspaces/default/keys/k1 and adjust the key's total limit","code":402,"metadata":{"limit_source":"openrouter_key_limit"}}}"#;
        assert_eq!(lacks(image), Some(Feature::Images));
        assert_eq!(lacks(audio), Some(Feature::AudioInput));
        assert_eq!(lacks(balance), Some(Feature::AudioInput));
        // A model that is gone, and a key without credit for anything.
        assert_eq!(
            lacks(br#"{"error":{"message":"No endpoints found for x/y.","code":404}}"#),
            None
        );
        assert_eq!(
            lacks(br#"{"error":{"message":"Insufficient credits","code":402}}"#),
            None
        );
    }

    #[test]
    fn inputs_too_long_are_told_from_other_errors() {
        let long: [&[u8]; 17] = [
            // Seen live on 2026-12-12: OpenRouter's own check.
            br#"{"error":{"message":"This endpoint's maximum context length is 256000 tokens. However, you requested about 300018 tokens (300002 of text input, 16 in the output). Please reduce the length of the input, or use the context-compression plugin to compress your prompt automatically.","code":400,"metadata":{"provider_name":null}}}"#,
            // As documented or reported: Groq, OpenAI, MiniMax, Workers AI, Anthropic for
            // the prompt and with max_tokens, llama.cpp, Z.ai, Cohere, Gemini, xAI,
            // Perplexity, Kimi, OpenCode Go, and Bedrock through OpenRouter.
            br#"{"error":{"message":"Please reduce the length of the messages or completion.","type":"invalid_request_error","param":"messages","code":"context_length_exceeded"}}"#,
            br#"{"error":{"message":"Your input exceeds the context window of this model. Please adjust your input and try again.","type":"invalid_request_error","param":"messages","code":"context_length_exceeded"}}"#,
            br#"{"type":"error","error":{"type":"invalid_request_error","message":"invalid params, context window exceeds limit (2013)"}}"#,
            br#"{"errors":[{"message":"AiError: Ai: The estimated number of input and maximum output tokens (300000) exceeded this model context window limit (262144). (a1b2)","code":5021}],"success":false}"#,
            br#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#,
            br#"{"type":"error","error":{"type":"invalid_request_error","message":"input length and `max_tokens` exceed context limit: 197000 + 8192 > 200000, decrease input length or `max_tokens` and try again"}}"#,
            br#"{"error":{"code":400,"message":"request (300000 tokens) exceeds the available context size (262144 tokens), try increasing it","type":"exceed_context_size_error","n_prompt_tokens":300000,"n_ctx":262144}}"#,
            br#"{"error":{"code":"1261","message":"Prompt too long"}}"#,
            br#"{"message":"too many tokens: total number of tokens in the prompt cannot exceed 128000 - received 130000."}"#,
            br#"{"message":"too many tokens: size limit exceeded by 2000 tokens."}"#,
            br#"[{"error":{"code":400,"message":"The input token count (1200000) exceeds the maximum number of tokens allowed (1048576).","status":"INVALID_ARGUMENT"}}]"#,
            br#"{"code":"invalid-argument","error":"This model's maximum prompt length is 131072 but the request contains 140000 tokens."}"#,
            br#"{"error":{"message":"The total length of all messages is too long.","type":"invalid_request_error"}}"#,
            br#"{"error":{"message":"Invalid request: Your request exceeded model token limit: 262144 (requested: 300000)","type":"invalid_request_error"}}"#,
            br#"{"error":{"message":"Upstream request failed: [unsupported_request] This text request is too large for the model's configured input limit.","type":"server_error","param":null,"code":"upstream_error"}}"#,
            br#"{"error":{"message":"Provider returned error","code":400,"metadata":{"raw":"{\"message\":\"Input is too long for requested model.\"}","provider_name":"Amazon Bedrock"}}}"#,
        ];
        for body in long {
            assert!(too_long(body), "{}", String::from_utf8_lossy(body));
        }
        assert!(matches!(reported(long[0]), Error::TooLong(_)), "also in a stream");
        // Errors about one field's length, the output, rate limits in tokens, a server's
        // full cache, and another invalid parameter with MiniMax's code.
        let others: [&[u8]; 6] = [
            br#"{"error":{"message":"Invalid 'messages[0].content': string too long. Expected a string with maximum length 10485760, but got a string with length 10485761 instead.","type":"invalid_request_error","param":"messages[0].content","code":"string_above_max_length"}}"#,
            br#"{"error":{"message":"max_tokens is too large: 200000. This model supports at most 128000 completion tokens, whereas you provided 200000.","type":"invalid_request_error","param":"max_tokens","code":"invalid_value"}}"#,
            br#"{"error":{"message":"Request too large for model `llama-4-scout` in organization `org_1` service tier `on_demand` on tokens per minute (TPM): Limit 12000, Requested 20000, please reduce your message size and try again.","type":"tokens","code":"rate_limit_exceeded"}}"#,
            br#"{"message":"Too many tokens, please wait before trying again."}"#,
            br#"{"error":{"code":500,"message":"Context size has been exceeded.","type":"server_error"}}"#,
            br#"{"type":"error","error":{"type":"bad_request_error","message":"invalid params, model \"MiniMax-M3.1-Flash\" requires adaptive thinking; thinking.type=\"disabled\" (2013)","http_code":"400"}}"#,
        ];
        for body in others {
            assert!(!too_long(body), "{}", String::from_utf8_lossy(body));
        }
    }
}
