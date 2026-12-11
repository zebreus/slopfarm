use std::time::Duration;

use http::StatusCode;
use serde_json::Value;
use slopfarm_types::{ErrorBody, FinishReason, Reported};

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
    Unsupported(crate::Feature),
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
pub(crate) fn censored(body: &[u8]) -> bool {
    let body = String::from_utf8_lossy(body).to_lowercase();
    REFUSALS.iter().any(|words| body.contains(words))
}

/// Whether a refusal is for sexual content with minors, as OpenAI's moderation names it
/// and OpenRouter passes it on: no model is to answer that.
pub fn about_minors(body: &ErrorBody) -> bool {
    let body = serde_json::to_string(body).unwrap_or_default().to_lowercase();
    ["sexual/minors", "csam"].iter().any(|words| body.contains(words))
}

/// The error that an endpoint reported in a successful response.
pub(crate) fn reported(data: &[u8]) -> Error {
    let body = Box::new(error_body(data));
    match censored(data) {
        true => Error::Censored(body),
        false => Error::Reported(body),
    }
}

/// The refusal in an answer, whole or a chunk of one: a choice that refuses, as OpenAI's
/// models may for structured outputs, or that a content filter stopped.
pub fn refusal(answer: &impl Reported) -> Option<Error> {
    let filtered = || (answer.finish_reasons()).any(|(_, reason)| *reason == FinishReason::ContentFilter);
    let message = match answer.refusal() {
        Some(refusal) => refusal,
        None if filtered() => "a content filter stopped the answer",
        None => return None,
    };
    Some(Error::Censored(Box::new(ErrorBody::new(
        "invalid_request_error",
        message,
    ))))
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
        use slopfarm_types::{ChatCompletion, ChatCompletionChunk};
        let answer = |message: Value, finish: &str| -> ChatCompletion {
            let choice = json!({"index": 0, "message": message, "finish_reason": finish});
            serde_json::from_value(json!({"id": "x", "choices": [choice]})).unwrap()
        };
        let chunk = |delta: Value, finish: Value| -> ChatCompletionChunk {
            let choice = json!({"index": 0, "delta": delta, "finish_reason": finish});
            serde_json::from_value(json!({"id": "x", "choices": [choice]})).unwrap()
        };
        let message = |error: Option<Error>| match error {
            Some(Error::Censored(body)) => body.message,
            other => panic!("{other:?}"),
        };
        // OpenAI's refusal, and a content filter, as Azure's.
        let refused = json!({"role": "assistant", "content": null, "refusal": "I can't help with that."});
        assert_eq!(message(refusal(&answer(refused, "stop"))), "I can't help with that.");
        let filtered = answer(json!({"role": "assistant", "content": ""}), "content_filter");
        assert_eq!(message(refusal(&filtered)), "a content filter stopped the answer");
        assert_eq!(
            message(refusal(&chunk(json!({"refusal": "I can't"}), Value::Null))),
            "I can't"
        );
        assert!(refusal(&chunk(json!({}), json!("content_filter"))).is_some());
        // Answers, with `"refusal": null` or empty, as many providers send.
        for refused in [Value::Null, json!("")] {
            let answered = json!({"role": "assistant", "content": "Hi", "refusal": refused});
            assert!(refusal(&answer(answered, "stop")).is_none());
            assert!(refusal(&chunk(json!({"role": "assistant", "refusal": refused}), Value::Null)).is_none());
        }
        assert!(refusal(&answer(json!({"role": "assistant", "content": "Hi"}), "length")).is_none());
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
}
