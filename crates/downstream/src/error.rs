use std::time::Duration;

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use slopfarm_types::{ErrorBody, ErrorResponse};

/// An error as consumers receive it: a status and an OpenAI-shaped body.
#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    pub status: StatusCode,
    pub body: Box<ErrorBody>,
    /// When to try again, sent as `Retry-After` in whole seconds, rounded up.
    pub retry_after: Option<Duration>,
}

impl Error {
    pub fn new(status: StatusCode, kind: &str, message: impl Into<String>) -> Self {
        Self::from_body(status, ErrorBody::new(kind, message))
    }

    pub fn from_body(status: StatusCode, body: impl Into<Box<ErrorBody>>) -> Self {
        Self {
            status,
            body: body.into(),
            retry_after: None,
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request_error", message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "authentication_error", message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found_error", message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "permission_error", message)
    }

    /// An upstream endpoint failed or could not be reached.
    pub fn bad_gateway(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, "upstream_error", message)
    }

    /// slopfarm itself failed, such as at reading its database.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "server_error", message)
    }

    /// slopfarm has nowhere to send the request now.
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "server_error", message)
    }

    /// The request asks for a feature that slopfarm cannot serve.
    pub fn unsupported(feature: impl std::fmt::Display, message: impl Into<String>) -> Self {
        Self::bad_request(message)
            .with_code("unsupported_feature")
            .with_param(feature)
    }

    /// An upstream endpoint did not answer in time.
    pub fn gateway_timeout(message: impl Into<String>) -> Self {
        Self::new(StatusCode::GATEWAY_TIMEOUT, "timeout_error", message)
    }

    /// The error with a code that programs can tell apart.
    pub fn with_code(mut self, code: &str) -> Self {
        self.body.code = Some(code.into());
        self
    }

    /// The error with the parameter of the request that it is about.
    pub fn with_param(mut self, param: impl std::fmt::Display) -> Self {
        self.body.param = Some(param.to_string());
        self
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.status, self.body.message)
    }
}

impl std::error::Error for Error {}

/// A request body that could not be read, such as one over the size limit.
impl From<axum::extract::rejection::BytesRejection> for Error {
    fn from(rejection: axum::extract::rejection::BytesRejection) -> Self {
        Self::new(rejection.status(), "invalid_request_error", rejection.body_text())
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let mut response = (self.status, axum::Json(ErrorResponse { error: *self.body })).into_response();
        if let Some(wait) = self.retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(crate::seconds(wait)));
        }
        response
    }
}
