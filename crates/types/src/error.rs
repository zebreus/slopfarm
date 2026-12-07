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
}
