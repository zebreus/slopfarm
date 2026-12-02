use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use crate::{Extra, Value};

/// The body of an error response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: ErrorBody,
}

/// What went wrong.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    #[serde(default)]
    pub message: String,
    /// The error class, such as `invalid_request_error`.
    #[serde(rename = "type")]
    pub kind: Option<String>,
    /// The request parameter that caused the error.
    pub param: Option<String>,
    /// A machine-readable code. Some providers send a number.
    pub code: Option<Value>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl ErrorBody {
    /// An error of the given class.
    pub fn new(kind: &str, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: Some(kind.to_owned()),
            ..Self::default()
        }
    }

    /// Reads an error from a response body of any shape.
    ///
    /// Providers send `{"error": {...}}`, `{"error": "..."}`, a bare error object, a list
    /// of those (Gemini), `{"detail": ...}` (FastAPI servers), or plain text; anything
    /// else becomes the message.
    pub fn from_bytes(body: &[u8]) -> Self {
        let text = || Self {
            message: String::from_utf8_lossy(body).trim().to_owned(),
            ..Self::default()
        };
        serde_json::from_slice(body)
            .ok()
            .and_then(Self::from_value)
            .unwrap_or_else(text)
    }

    fn from_value(value: Value) -> Option<Self> {
        match value {
            Value::Array(items) => items.into_iter().next().and_then(Self::from_value),
            Value::Object(mut object) => {
                if let Some(error) = object.remove("error") {
                    return match error {
                        Value::String(message) => Some(Self {
                            message,
                            ..Self::default()
                        }),
                        error => Self::from_value(error),
                    };
                }
                match object.remove("detail") {
                    Some(Value::String(message)) => {
                        return Some(Self {
                            message,
                            ..Self::default()
                        });
                    }
                    // FastAPI's validation errors.
                    Some(Value::Array(problems)) => {
                        let messages: Vec<_> = problems
                            .iter()
                            .filter_map(|p| p.get("msg").and_then(Value::as_str))
                            .collect();
                        let message = messages.join("; ");
                        return Some(Self::new("invalid_request_error", message));
                    }
                    _ => {}
                }
                serde_json::from_value::<Self>(Value::Object(object))
                    .ok()
                    .filter(|e| !e.message.is_empty())
            }
            _ => None,
        }
    }
}
