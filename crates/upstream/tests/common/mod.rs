//! What the client tests share: a mock server on a free port and a client of it, and a
//! request and chunks to send through it. Each test binary uses part of it.
#![allow(dead_code)]

use std::convert::Infallible;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::MethodRouter;
use futures_util::Stream;
use serde_json::json;
use slopfarm_types::{ChatRequest, Message};
use slopfarm_upstream::Client;

/// Serves `router` on a free local port; the base URL of its `/v1` API.
pub async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}/v1")
}

/// A client of `router`, served on a free local port.
pub async fn connect(router: Router) -> Client {
    Client::new(&serve(router).await).unwrap()
}

/// A server that answers chat completions with `handler`.
pub fn chat(handler: MethodRouter) -> Router {
    Router::new().route("/v1/chat/completions", handler)
}

/// A response that streams these frames, as a server sends them.
pub fn event_stream(frames: impl Stream<Item = Result<Bytes, Infallible>> + Send + 'static) -> Response {
    ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(frames)).into_response()
}

/// A response that streams these pieces, each a frame of its own.
pub fn sse(pieces: impl IntoIterator<Item = impl Into<Bytes>>) -> Response {
    let frames: Vec<_> = pieces.into_iter().map(|p| Ok(p.into())).collect();
    event_stream(futures_util::stream::iter(frames))
}

pub fn chunk(content: &str) -> String {
    json!({"id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "m",
           "choices": [{"index": 0, "delta": {"content": content}}]})
    .to_string()
}

pub fn request() -> ChatRequest {
    ChatRequest::new("m", vec![Message::user("hi")])
}
