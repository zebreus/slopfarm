use http::{HeaderValue, StatusCode};
use slopfarm_types::ErrorBody;

/// Why a request to an upstream endpoint failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid client configuration: {0}")]
    Config(String),
    #[error("cannot encode the request")]
    Encode(#[source] serde_json::Error),
    #[error("cannot reach the upstream endpoint")]
    Request(#[source] hyper_util::client::legacy::Error),
    #[error("cannot read the upstream response")]
    Body(#[source] hyper::Error),
    #[error("cannot decode the upstream response")]
    Decode(#[source] serde_json::Error),
    /// The endpoint answered with an error status.
    #[error("upstream responded {status}: {}", body.message)]
    Api {
        status: StatusCode,
        body: Box<ErrorBody>,
        /// When to try again, as the endpoint said in `Retry-After`.
        retry_after: Option<HeaderValue>,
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
    /// The request uses a feature that the endpoint lacks; nothing was sent.
    #[error("the upstream endpoint does not support {0}")]
    Unsupported(crate::Feature),
}
