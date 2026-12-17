//! The consumer-facing side: an OpenAI-compatible HTTP API, and decisions in System One's
//! shape.
//!
//! [`router`] turns a [`Service`] into axum routes and takes care of the HTTP side:
//! bearer tokens, body limits, OpenAI-shaped errors, `RateLimit` headers, and server-sent
//! events with keep-alive comments. When a consumer disconnects, the reply's stream is dropped,
//! which cancels whatever produces it. [`serve`] runs the routes on a socket.

mod error;
mod quota;
mod sse;

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequest, Path, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use futures_util::Stream;
use slopfarm_types::{ChatRequest, CompletionRequest, Decision, DecisionRequest, Endpoint, Model, ModelList, Streamed};
use tokio::net::TcpListener;

pub use axum::http::StatusCode;
pub use error::Error;
pub use quota::{Limit, Limits, ModelLimits, Quotas};

/// A wait in whole seconds, rounded up as consumers count waits: 0.2 s is 1 s.
pub fn seconds(wait: Duration) -> u64 {
    wait.as_secs() + u64::from(wait.subsec_nanos() > 0)
}

/// The largest request body, which leaves room for images and documents.
const BODY_LIMIT: usize = 64 * 1024 * 1024;

/// What answers consumer requests.
pub trait Service: Send + Sync + 'static {
    /// Who makes a request.
    type Caller: Send;

    /// Establishes the caller from the bearer token of a request.
    fn authenticate(&self, api_key: Option<&str>) -> Result<Self::Caller, Error>;

    /// Lists the models that the caller can use.
    fn models(&self, caller: Self::Caller) -> impl Future<Output = Result<ModelList, Error>> + Send;

    /// Describes one model.
    fn model(&self, caller: Self::Caller, id: String) -> impl Future<Output = Result<Model, Error>> + Send;

    /// What the caller may still use: the limits of its key and of each model it may use.
    fn quotas(&self, caller: Self::Caller) -> impl Future<Output = Result<Quotas, Error>> + Send;

    /// Answers a request about stored chat completions: listing, reading, updating or
    /// deleting them. The answer is JSON.
    fn stored(&self, caller: Self::Caller, request: Stored) -> impl Future<Output = Result<Bytes, Error>> + Send;
}

/// A request about stored chat completions.
#[derive(Debug, Clone)]
pub struct Stored {
    pub method: Method,
    /// The path below `/v1/chat/completions`: empty, `/{id}` or `/{id}/messages`.
    pub path: String,
    pub query: Option<String>,
    pub body: Bytes,
}

/// The answer to a request, and what of the request the answer leaves out.
pub struct Reply<E: Deliver> {
    pub answer: E::Answer,
    /// Hints of the request that the provider does not support and that were left
    /// out, such as `seed`; consumers see them in the `slopfarm-ignored` header.
    pub ignored: Vec<String>,
    /// The limits that the request counts against, which consumers see in the
    /// `RateLimit-Policy` and `RateLimit` headers.
    pub limits: Limits,
}

/// One response, or a stream of chunks.
pub enum Answer<E: Streamed> {
    Complete(E::Response),
    Stream(Chunks<E::Chunk>),
}

/// How consumers get the answers of an endpoint.
pub trait Deliver: Endpoint {
    /// What answers a request: a response, or where the endpoint streams, a stream.
    type Answer: Send;

    /// The answer as an HTTP response.
    fn respond(answer: Self::Answer) -> Response;
}

impl Deliver for ChatRequest {
    type Answer = Answer<Self>;

    fn respond(answer: Answer<Self>) -> Response {
        streamed(answer)
    }
}

impl Deliver for CompletionRequest {
    type Answer = Answer<Self>;

    fn respond(answer: Answer<Self>) -> Response {
        streamed(answer)
    }
}

impl Deliver for DecisionRequest {
    type Answer = Decision;

    fn respond(answer: Decision) -> Response {
        axum::Json(answer).into_response()
    }
}

/// A response as JSON, or a stream as server-sent events.
fn streamed<E: Streamed>(answer: Answer<E>) -> Response {
    match answer {
        Answer::Complete(response) => axum::Json(response).into_response(),
        Answer::Stream(chunks) => sse::response(chunks),
    }
}

/// The chunks of a streamed reply. An error ends the stream with an error event.
pub type Chunks<T> = Pin<Box<dyn Stream<Item = Result<T, Error>> + Send>>;

/// What answers the requests of an endpoint: chat completions, legacy text completions and
/// decisions.
pub trait Generate<E: Deliver>: Service {
    fn generate(
        self: Arc<Self>,
        caller: Self::Caller,
        request: E,
    ) -> impl Future<Output = Result<Reply<E>, Error>> + Send;
}

/// The routes of the API below `/v1`.
pub fn router<S: Generate<ChatRequest> + Generate<CompletionRequest> + Generate<DecisionRequest>>(
    service: S,
) -> Router {
    Router::new()
        .route(
            "/v1/chat/completions",
            post(generate::<S, ChatRequest>).get(stored::<S>),
        )
        // Only a stored completion and its messages, so that no path through an ID
        // reaches other endpoints of the provider.
        .route(
            "/v1/chat/completions/{id}",
            get(stored::<S>).post(stored::<S>).delete(stored::<S>),
        )
        .route("/v1/chat/completions/{id}/messages", get(stored::<S>))
        .route("/v1/completions", post(generate::<S, CompletionRequest>))
        .route("/v1/systemone", post(generate::<S, DecisionRequest>))
        .route("/v1/models", get(models::<S>))
        .route("/v1/models/{*model}", get(model::<S>))
        .route("/v1/quotas", get(quotas::<S>))
        .route("/v1/{*path}", any(|| async { Error::not_found("unknown endpoint") }))
        .method_not_allowed_fallback(|| async {
            Error::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "invalid_request_error",
                "method not allowed",
            )
        })
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(Arc::new(service))
}

/// The caller of a request, and then its body: a request without a key is refused before
/// its body is read.
async fn read<S: Service>(service: &S, request: Request) -> Result<(S::Caller, Bytes), Error> {
    let caller = service.authenticate(bearer(request.headers()))?;
    Ok((caller, Bytes::from_request(request, &()).await?))
}

async fn generate<S: Generate<E>, E: Deliver>(
    State(service): State<Arc<S>>,
    request: Request,
) -> Result<Response, Error> {
    let (caller, body) = read(&*service, request).await?;
    let request: E =
        serde_json::from_slice(&body).map_err(|e| Error::bad_request(format!("invalid request body: {e}")))?;
    let Reply {
        answer,
        ignored,
        limits,
    } = service.generate(caller, request).await?;
    let mut response = E::respond(answer);
    if !ignored.is_empty()
        && let Ok(value) = HeaderValue::try_from(ignored.join(", "))
    {
        response
            .headers_mut()
            .insert(HeaderName::from_static("slopfarm-ignored"), value);
    }
    response.headers_mut().extend(limits.headers());
    Ok(response)
}

async fn models<S: Service>(State(service): State<Arc<S>>, headers: HeaderMap) -> Result<axum::Json<ModelList>, Error> {
    let caller = service.authenticate(bearer(&headers))?;
    Ok(axum::Json(service.models(caller).await?))
}

async fn model<S: Service>(
    State(service): State<Arc<S>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<axum::Json<Model>, Error> {
    let caller = service.authenticate(bearer(&headers))?;
    Ok(axum::Json(service.model(caller, id).await?))
}

async fn quotas<S: Service>(State(service): State<Arc<S>>, headers: HeaderMap) -> Result<axum::Json<Quotas>, Error> {
    let caller = service.authenticate(bearer(&headers))?;
    Ok(axum::Json(service.quotas(caller).await?))
}

async fn stored<S: Service>(State(service): State<Arc<S>>, request: Request) -> Result<Response, Error> {
    let (method, uri) = (request.method().clone(), request.uri().clone());
    let (caller, body) = read(&*service, request).await?;
    let path = uri
        .path()
        .strip_prefix("/v1/chat/completions")
        .unwrap_or_default()
        .to_owned();
    let query = uri.query().map(str::to_owned);
    let json = service
        .stored(
            caller,
            Stored {
                method,
                path,
                query,
                body,
            },
        )
        .await?;
    Ok(([(header::CONTENT_TYPE, "application/json")], json).into_response())
}

/// Serves `app` on `listener` until `shutdown` resolves, then waits for open requests.
///
/// Nagle's algorithm is off, so small server-sent events leave at once instead of
/// waiting for the acknowledgement of the previous one.
pub async fn serve(
    listener: TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let listener = axum::serve::ListenerExt::tap_io(listener, |tcp| {
        // Fails only for sockets that are not TCP.
        let _ = tcp.set_nodelay(true);
    });
    axum::serve(listener, app).with_graceful_shutdown(shutdown).await
}

/// The token of an `Authorization: Bearer` header.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}
