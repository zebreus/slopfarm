//! Secrets in requests behind the gateway: the provider sees placeholders of the same
//! format, and the consumer gets the secrets back, whole and streamed.

mod common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use serde_json::{Value, json};

use common::{Setup, events, serve, sse, temp_dir};

/// The requests that the provider got, as JSON.
type Seen = Arc<Mutex<Vec<String>>>;

/// A provider that answers with the text of the last message, streamed in pieces of
/// five characters, and keeps every request it gets.
fn echo(seen: Seen) -> Router {
    let answer = move |axum::Json(body): axum::Json<Value>| async move {
        seen.lock().unwrap().push(body.to_string());
        let text = body["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned();
        let chunk = |choice: Value| json!({"id": "up", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [choice]});
        if body["stream"] == true {
            let pieces = text.chars().collect::<Vec<_>>();
            return sse(pieces
                .chunks(5)
                .map(|piece| chunk(json!({"index": 0, "delta": {"content": piece.iter().collect::<String>()}})))
                .chain([chunk(json!({"index": 0, "delta": {}, "finish_reason": "stop"}))]));
        }
        axum::Json(
            json!({"id": "up", "object": "chat.completion", "created": 1, "model": "m",
            "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": text}}]}),
        )
        .into_response()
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
        let body = json!({"model": "echo/m", "stream": stream, "messages": [{"role": "user", "content": text}]});
        let response = self.post(None, &body).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = common::text(response).await;
        if !stream {
            let answer: Value = serde_json::from_str(&body).unwrap();
            return answer["choices"][0]["message"]["content"].as_str().unwrap().to_owned();
        }
        events(&body)
            .into_iter()
            .filter(|event| *event != "[DONE]")
            .flat_map(|event| {
                serde_json::from_str::<Value>(event).unwrap()["choices"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .filter_map(|choice| choice["delta"]["content"].as_str().map(str::to_owned))
            .collect()
    }
}

/// Secrets of four kinds, built from pieces so that scanners do not take them for real:
/// the last of a provider that no kind names.
fn secrets() -> [String; 4] {
    [
        format!("{}{}", "AK", "IAQ3ZRV7T2N8LMXWCB"),
        format!("{}{}", "gh", "p_Zq8XkL2mN4pR6sT8vW0yA1bC3dE5fG7hJ9kM"),
        format!("{}{}", "sk-ant-", "api03-") + &"Ab3_Cd5-Ef7Gh9Ij1Kl3Mn5Op7Qr9St1Uv3Wx5Yz7".repeat(2) + "AA",
        format!("{}{}", "ow", "m_9ddjgs3fse747mq384908krdxqx293rr8frenvrt98rxm"),
    ]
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

    let seen = setup.mock.lock().unwrap().clone();
    for sent in seen.iter() {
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
    let content = |sent: &str| serde_json::from_str::<Value>(sent).unwrap()["messages"][0]["content"].clone();
    assert_eq!(
        content(&seen[0]),
        content(&seen[1]),
        "the same secret gets the same placeholder"
    );

    let prose = "Log in with hunter2hunter2.";
    assert_eq!(setup.ask(prose, true).await, prose);
    let sent = setup.mock.lock().unwrap()[2].clone();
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
    assert!(setup.mock.lock().unwrap()[0].contains(aws.as_str()));
}
