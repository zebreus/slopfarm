//! The client against providers that misbehave.

use std::convert::Infallible;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post};
use futures_util::{Stream, StreamExt};
use serde_json::{Value, json};
use slopfarm_types::{ChatRequest, FinishReason, Message, Role};
use slopfarm_upstream::{Client, Error, Method};

async fn serve(router: Router) -> Client {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Client::new(&format!("http://{addr}/v1")).unwrap()
}

fn chat(router_handler: axum::routing::MethodRouter) -> Router {
    Router::new().route("/v1/chat/completions", router_handler)
}

fn event_stream(body: impl Stream<Item = Result<Bytes, Infallible>> + Send + 'static) -> Response {
    ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(body)).into_response()
}

fn chunk(content: &str) -> String {
    json!({"id": "c", "choices": [{"index": 0, "delta": {"content": content}}]}).to_string()
}

fn request() -> ChatRequest {
    ChatRequest::new("m", vec![Message::user("hi")])
}

#[tokio::test]
async fn provider_that_never_answers_times_out() {
    let client = serve(chat(post(std::future::pending::<&'static str>))).await;
    let client = client.timeout(Duration::from_millis(200));
    assert!(matches!(client.send(&mut request()).await, Err(Error::Timeout)));
    assert!(matches!(client.stream(&mut request()).await, Err(Error::Timeout)));
}

#[tokio::test]
async fn silent_stream_stalls() {
    let client = serve(chat(post(|| async {
        let first = futures_util::stream::iter([Ok(Bytes::from(format!("data: {}\n\n", chunk("a"))))]);
        event_stream(first.chain(futures_util::stream::pending()))
    })))
    .await;
    let client = client.idle_timeout(Duration::from_millis(200));
    let chunks: Vec<_> = client.stream(&mut request()).await.unwrap().collect().await;
    assert!(chunks[0].is_ok());
    assert!(matches!(chunks[1], Err(Error::Stalled)));
    assert_eq!(chunks.len(), 2);
}

#[tokio::test]
async fn comments_keep_a_stream_alive() {
    let client = serve(chat(post(|| async {
        let pings = futures_util::stream::unfold(0, |n| async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let event = match n {
                0..5 => ": OPENROUTER PROCESSING\n\n".to_owned(),
                5 => format!("data: {}\n\n", chunk("late")),
                6 => "data: [DONE]\n\n".to_owned(),
                _ => return None,
            };
            Some((Ok(Bytes::from(event)), n + 1))
        });
        event_stream(pings)
    })))
    .await;
    // Silence never lasts 300 ms, although the first chunk comes after 600 ms.
    let client = client.idle_timeout(Duration::from_millis(300));
    let chunks: Vec<_> = client.stream(&mut request()).await.unwrap().collect().await;
    assert_eq!(chunks.len(), 1);
    assert_eq!(
        chunks[0].as_ref().unwrap().choices[0].delta.content.as_deref(),
        Some("late")
    );
}

#[tokio::test]
async fn rate_limits_keep_retry_after() {
    let client = serve(chat(post(|| async {
        let body = json!({"error": {"message": "slow down", "type": "rate_limit_error"}}).to_string();
        (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "7")], body)
    })))
    .await;
    let Err(Error::Api {
        status,
        retry_after,
        body,
    }) = client.send(&mut request()).await
    else {
        panic!()
    };
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(retry_after.unwrap(), "7");
    assert_eq!(body.message, "slow down");
}

#[tokio::test]
async fn error_bodies_that_are_empty_or_huge() {
    let client = serve(
        Router::new()
            .route(
                "/v1/chat/completions",
                post(|| async { StatusCode::SERVICE_UNAVAILABLE }),
            )
            .route(
                "/v1/completions",
                post(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "x".repeat(1 << 20)) }),
            ),
    )
    .await;
    let Err(Error::Api { body, .. }) = client.send(&mut request()).await else {
        panic!()
    };
    assert_eq!(body.message, "503 Service Unavailable");

    let mut completion = slopfarm_types::CompletionRequest {
        model: "m".into(),
        ..Default::default()
    };
    let Err(Error::Api { status, body, .. }) = client.send(&mut completion).await else {
        panic!()
    };
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body.message.len(), 64 * 1024, "cut off, not dropped");
}

#[tokio::test]
async fn provider_that_ignores_the_stream_flag() {
    let client = serve(chat(post(|| async {
        axum::Json(json!({
            "id": "whole", "object": "chat.completion", "created": 1, "model": "m",
            "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                "role": "assistant", "content": "Let me check.", "reasoning_content": "hmm",
                "tool_calls": [
                    {"id": "a", "type": "function", "function": {"name": "f", "arguments": "{}"}},
                    {"id": "b", "type": "custom", "custom": {"name": "g", "input": "x"}}
                ]}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}
        }))
    })))
    .await;
    let chunks: Vec<_> = client.stream(&mut request()).await.unwrap().collect().await;
    assert_eq!(chunks.len(), 1);
    let chunk = chunks[0].as_ref().unwrap();
    assert_eq!(chunk.object, "chat.completion.chunk");
    let choice = &chunk.choices[0];
    assert_eq!(choice.delta.role, Some(Role::Assistant));
    assert_eq!(choice.delta.content.as_deref(), Some("Let me check."));
    assert_eq!(choice.delta.extra["reasoning_content"], "hmm");
    assert_eq!(choice.finish_reason, Some(FinishReason::ToolCalls));
    let calls = choice.delta.tool_calls.as_ref().unwrap();
    assert_eq!((calls[0].index, calls[0].id.as_deref()), (Some(0), Some("a")));
    assert_eq!(calls[1].index, Some(1));
    assert_eq!(calls[1].custom.as_ref().unwrap().input.as_deref(), Some("x"));
    assert_eq!(chunk.usage.as_ref().unwrap().total_tokens, 3);
}

#[tokio::test]
async fn error_object_in_a_successful_answer() {
    let client = serve(chat(post(|| async {
        axum::Json(json!({"error": {"message": "quota exceeded", "code": 402}}))
    })))
    .await;
    assert!(
        matches!(client.send(&mut request()).await, Err(Error::Reported(body)) if body.message == "quota exceeded")
    );
    assert!(matches!(client.stream(&mut request()).await, Err(Error::Reported(_))));
}

#[tokio::test]
async fn multibyte_characters_split_across_frames() {
    let text = "Grüße 🐖, 猪!";
    let client = serve(chat(post(move || async move {
        let body = format!("data: {}\n\ndata: [DONE]\n\n", chunk(text)).into_bytes();
        // One byte per frame splits every multibyte character.
        let frames: Vec<_> = body.into_iter().map(|b| Ok(Bytes::from(vec![b]))).collect();
        event_stream(futures_util::stream::iter(frames))
    })))
    .await;
    let chunks: Vec<_> = client.stream(&mut request()).await.unwrap().collect().await;
    assert_eq!(
        chunks[0].as_ref().unwrap().choices[0].delta.content.as_deref(),
        Some(text)
    );
}

#[tokio::test]
async fn huge_events() {
    let big = "x".repeat(4 << 20);
    let expected = big.clone();
    let client = serve(chat(post(move || async move {
        event_stream(futures_util::stream::iter([Ok(Bytes::from(format!(
            "data: {}\n\ndata: [DONE]\n\n",
            chunk(&big)
        )))]))
    })))
    .await;
    let chunks: Vec<_> = client.stream(&mut request()).await.unwrap().collect().await;
    assert_eq!(
        chunks[0].as_ref().unwrap().choices[0].delta.content.as_deref(),
        Some(expected.as_str())
    );
}

#[tokio::test]
async fn done_markers_with_odd_spacing() {
    for done in ["data:[DONE]\n\n", "data: [DONE] \r\n\r\n", "data:  [DONE]\n\n"] {
        let client = serve(chat(post(move || async move {
            let body = format!("data: {}\n\n{done}data: {}\n\n", chunk("a"), chunk("after"));
            event_stream(futures_util::stream::iter([Ok(Bytes::from(body))]))
        })))
        .await;
        let chunks: Vec<_> = client.stream(&mut request()).await.unwrap().collect().await;
        assert_eq!(chunks.len(), 1, "{done:?}");
    }
}

#[tokio::test]
async fn refusals_stream_as_typed_deltas() {
    let client = serve(chat(post(|| async {
        let events = [
            json!({"id": "r", "choices": [{"index": 0, "delta": {"role": "assistant", "content": null, "refusal": ""}}]}),
            json!({"id": "r", "choices": [{"index": 0, "delta": {"refusal": "I can't help with that."}}]}),
            json!({"id": "r", "choices": [{"index": 0, "delta": {}, "finish_reason": "content_filter"}]}),
        ];
        let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect::<String>() + "data: [DONE]\n\n";
        event_stream(futures_util::stream::iter([Ok(Bytes::from(body))]))
    })))
    .await;
    let chunks: Vec<_> = client
        .stream(&mut request())
        .await
        .unwrap()
        .map(Result::unwrap)
        .collect()
        .await;
    assert_eq!(
        chunks[1].choices[0].delta.refusal.as_deref(),
        Some("I can't help with that.")
    );
    assert_eq!(chunks[2].choices[0].finish_reason, Some(FinishReason::ContentFilter));
}

#[tokio::test]
async fn stored_completions_pass_through() {
    let client = serve(Router::new().route(
        "/v1/chat/completions/{*rest}",
        any(
            |method: axum::http::Method, uri: axum::http::Uri, body: Bytes| async move {
                axum::Json(
                    json!({"method": method.as_str(), "uri": uri.to_string(), "body": String::from_utf8_lossy(&body)}),
                )
            },
        ),
    ))
    .await;
    let answer = client
        .stored(Method::GET, "/chatcmpl-1/messages?limit=2", Bytes::new())
        .await
        .unwrap();
    let answer: Value = serde_json::from_slice(&answer).unwrap();
    assert_eq!(answer["uri"], "/v1/chat/completions/chatcmpl-1/messages?limit=2");
    let answer = client
        .stored(Method::POST, "/chatcmpl-1", Bytes::from(r#"{"metadata":{}}"#))
        .await
        .unwrap();
    let answer: Value = serde_json::from_slice(&answer).unwrap();
    assert_eq!(
        (answer["method"].as_str(), answer["body"].as_str()),
        (Some("POST"), Some(r#"{"metadata":{}}"#))
    );
}

#[tokio::test]
async fn what_the_provider_lacks_is_refused_before_sending() {
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let counter = hits.clone();
    let client = serve(chat(post(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async { "{}" }
    })))
    .await;
    use slopfarm_upstream::{Capabilities, Feature};
    let client = client.with_capabilities(Capabilities::without([Feature::Logprobs, Feature::Streaming]));
    let mut asking = request();
    asking.logprobs = Some(true);
    assert!(matches!(
        client.send(&mut asking).await,
        Err(Error::Unsupported(Feature::Logprobs))
    ));
    assert!(matches!(
        client.stream(&mut request()).await,
        Err(Error::Unsupported(Feature::Streaming))
    ));
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing reached the provider"
    );
}
