//! Secrets in requests behind the gateway: the provider sees placeholders of the same
//! format, and the consumer gets the secrets back, whole and streamed.

mod common;

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use serde_json::{Value, json};

use common::{Seen, Setup, chunk, chunks, completion, secrets, serve, sse, streamed_text, temp_dir};

/// A provider that answers with the text of the last message, streamed in pieces of
/// five characters, and keeps every request it gets.
fn echo(seen: Seen) -> Router {
    let answer = move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
        seen.push(headers, body.clone());
        let text = body["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned();
        if body["stream"] == true {
            let pieces = text.chars().collect::<Vec<_>>();
            return sse(pieces
                .chunks(5)
                .map(|piece| {
                    chunk(
                        "m",
                        json!([{"index": 0, "delta": {"content": piece.iter().collect::<String>()}}]),
                    )
                })
                .chain([chunk("m", json!([{"index": 0, "delta": {}, "finish_reason": "stop"}]))]));
        }
        completion("m", &text, Value::Null)
    };
    Router::new().route("/v1/chat/completions", post(answer))
}

async fn gateway(hide: bool) -> Setup<Seen> {
    let seen = Seen::default();
    let base = serve(echo(seen.clone())).await;
    let config = format!("hide_secrets = {hide}\n[providers.echo]\nbase_url = \"{base}\"\n");
    Setup::new(seen, temp_dir(), &config).await
}

impl Setup<Seen> {
    /// The answer to a message with the text, whole or streamed.
    async fn ask(&self, text: &str, stream: bool) -> String {
        let body =
            json!({"model": "internal/echo/m", "stream": stream, "messages": [{"role": "user", "content": text}]});
        let response = self.post(None, &body).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = common::text(response).await;
        if !stream {
            let answer: Value = serde_json::from_str(&body).unwrap();
            return answer["choices"][0]["message"]["content"].as_str().unwrap().to_owned();
        }
        streamed_text(&chunks(&body), 0)
    }
}

#[tokio::test]
async fn providers_see_placeholders_and_consumers_their_secrets() {
    let setup = gateway(true).await;
    let [aws, github, anthropic, weather] = secrets();
    let text = format!(
        "AWS key {aws}, GitHub token {github}, Claude key {anthropic}, weather key {weather}.\nDB_PASSWORD=hunter2hunter2\n"
    );

    assert_eq!(setup.ask(&text, false).await, text, "whole");
    assert_eq!(
        setup.ask(&text, true).await,
        text,
        "streamed in pieces that split placeholders"
    );

    let seen = setup.mock.0.lock().unwrap().clone();
    for (_, sent) in &seen {
        let sent = sent.to_string();
        for secret in [&aws, &github, &anthropic, &weather, &"hunter2hunter2".to_owned()] {
            assert!(!sent.contains(secret.as_str()), "{secret} reached the provider: {sent}");
        }
        for kept in [
            "AWS key AKIA",
            "GitHub token ghp_",
            "Claude key sk-ant-api03-",
            "weather key owm_",
            "DB_PASSWORD=",
        ] {
            assert!(sent.contains(kept), "{kept} stays: {sent}");
        }
    }
    assert_eq!(
        seen[0].1["messages"][0]["content"], seen[1].1["messages"][0]["content"],
        "the same secret gets the same placeholder"
    );

    let prose = "Log in with hunter2hunter2.";
    assert_eq!(setup.ask(prose, true).await, prose);
    let sent = setup.mock.last().1.to_string();
    assert!(
        !sent.contains("hunter2hunter2"),
        "a secret found once is hidden anywhere: {sent}"
    );
}

#[tokio::test]
async fn hiding_can_be_turned_off() {
    let setup = gateway(false).await;
    let [aws, ..] = secrets();
    setup.ask(&format!("key {aws}"), false).await;
    assert!(setup.mock.last().1.to_string().contains(aws.as_str()));
}
