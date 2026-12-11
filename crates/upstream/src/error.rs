use std::time::Duration;

use http::StatusCode;
use serde_json::Value;
use slopfarm_types::ErrorBody;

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
}
