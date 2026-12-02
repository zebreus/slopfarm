//! The consumer-facing side: an OpenAI-compatible HTTP API.
//!
//! [`router`] turns a [`Service`] into axum routes and takes care of the HTTP side:
//! bearer tokens, body limits, OpenAI-shaped errors, and server-sent events with
//! keep-alive comments. When a consumer disconnects, the reply's stream is dropped,
//! which cancels whatever produces it. [`serve`] runs the routes on a socket.

mod error;
mod sse;

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use futures_core::Stream;
use slopfarm_types::{ChatRequest, CompletionRequest, Endpoint, Model, ModelList};
use tokio::net::TcpListener;

pub use axum::http::StatusCode;
pub use error::Error;

/// The largest request body, which leaves room for images and documents.
const BODY_LIMIT: usize = 64 * 1024 * 1024;

/// What answers consumer requests.
pub trait Service: Send + Sync + 'static {
    /// Who makes a request.
    type Caller: Send;

    /// Establishes the caller from the bearer token of a request.
    fn authenticate(&self, api_key: Option<&str>) -> Result<Self::Caller, Error>;

    /// Answers a chat completion request.
    fn chat(
        &self,
        caller: Self::Caller,
        request: ChatRequest,
    ) -> impl Future<Output = Result<Reply<ChatRequest>, Error>> + Send;

    /// Answers a legacy text completion request.
    fn completion(
        &self,
        caller: Self::Caller,
        request: CompletionRequest,
    ) -> impl Future<Output = Result<Reply<CompletionRequest>, Error>> + Send;

    /// Lists the models that the caller can use.
    fn models(&self, caller: Self::Caller) -> impl Future<Output = Result<ModelList, Error>> + Send;

    /// Describes one model.
    fn model(&self, caller: Self::Caller, id: String) -> impl Future<Output = Result<Model, Error>> + Send;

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
pub struct Reply<E: Endpoint> {
    pub answer: Answer<E>,
    /// Hints of the request that the provider does not support and that were left
    /// out, such as `seed`; consumers see them in the `slopfarm-ignored` header.
    pub ignored: Vec<String>,
}

/// One response, or a stream of chunks.
pub enum Answer<E: Endpoint> {
    Complete(E::Response),
    Stream(Chunks<E::Chunk>),
}

impl<E: Endpoint> From<Answer<E>> for Reply<E> {
    fn from(answer: Answer<E>) -> Self {
        Self {
            answer,
            ignored: Vec::new(),
        }
    }
}

/// The chunks of a streamed reply. An error ends the stream with an error event.
pub type Chunks<T> = Pin<Box<dyn Stream<Item = Result<T, Error>> + Send>>;

/// The routes of the API below `/v1`.
pub fn router<S: Service>(service: S) -> Router {
    Router::new()
        .route(
            "/v1/chat/completions",
            post(generate::<S, ChatRequest>).get(stored::<S>),
        )
        .route(
            "/v1/chat/completions/{*path}",
            get(stored::<S>).post(stored::<S>).delete(stored::<S>),
        )
        .route("/v1/completions", post(generate::<S, CompletionRequest>))
        .route("/v1/models", get(models::<S>))
        .route("/v1/models/{*model}", get(model::<S>))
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

/// An endpoint that generates text, routed to its method of the service.
trait Generate: Endpoint + Sized {
    fn generate<S: Service>(
        service: &S,
        caller: S::Caller,
        request: Self,
    ) -> impl Future<Output = Result<Reply<Self>, Error>> + Send;
}

impl Generate for ChatRequest {
    fn generate<S: Service>(
        service: &S,
        caller: S::Caller,
        request: Self,
    ) -> impl Future<Output = Result<Reply<Self>, Error>> + Send {
        service.chat(caller, request)
    }
}

impl Generate for CompletionRequest {
    fn generate<S: Service>(
        service: &S,
        caller: S::Caller,
        request: Self,
    ) -> impl Future<Output = Result<Reply<Self>, Error>> + Send {
        service.completion(caller, request)
    }
}

async fn generate<S: Service, E: Generate>(
    State(service): State<Arc<S>>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Error> {
    let caller = service.authenticate(bearer(&headers))?;
    let body =
        body.map_err(|rejection| Error::new(rejection.status(), "invalid_request_error", rejection.body_text()))?;
    let request: E =
        serde_json::from_slice(&body).map_err(|e| Error::bad_request(format!("invalid request body: {e}")))?;
    let Reply { answer, ignored } = E::generate(&*service, caller, request).await?;
    let mut response = match answer {
        Answer::Complete(response) => axum::Json(response).into_response(),
        Answer::Stream(chunks) => sse::response(chunks),
    };
    if !ignored.is_empty()
        && let Ok(value) = HeaderValue::try_from(ignored.join(", "))
    {
        response
            .headers_mut()
            .insert(HeaderName::from_static("slopfarm-ignored"), value);
    }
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

async fn stored<S: Service>(
    State(service): State<Arc<S>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Error> {
    let caller = service.authenticate(bearer(&headers))?;
    let body =
        body.map_err(|rejection| Error::new(rejection.status(), "invalid_request_error", rejection.body_text()))?;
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
