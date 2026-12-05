//! What the client tests share: a mock server on a free port, and a request and chunks
//! to send through it. Each test binary uses part of it.
#![allow(dead_code)]

use axum::Router;
use serde_json::json;
use slopfarm_types::{ChatRequest, Message};

/// Serves `router` on a free local port; the base URL of its `/v1` API.
pub async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}/v1")
}

pub fn chunk(content: &str) -> String {
    json!({"id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "m",
           "choices": [{"index": 0, "delta": {"content": content}}]})
    .to_string()
}

pub fn request() -> ChatRequest {
    ChatRequest::new("m", vec![Message::user("hi")])
}
