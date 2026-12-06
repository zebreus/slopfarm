//! What the journal keeps of a request behind the gateway: each provider it went to, and
//! the bodies on both sides as they went over the wire.

mod common;

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use serde_json::{Value, json};
use slopfarm_core::{Place, Store};

use common::{Setup, serve, sse, temp_dir};

/// A secret that the provider must never see, built from pieces so that scanners do not
/// take it for real.
fn secret() -> String {
    format!("{}{}", "AK", "IAQ3ZRV7T2N8LMXWCB")
}

/// A gateway with an alias whose first provider is down and whose second streams the
/// text of the last message back.
async fn gateway(keep_days_body: u32) -> Setup<()> {
    let down = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let error = json!({"error": {"message": "overloaded", "type": "server_error"}});
            (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(error)).into_response()
        }),
    );
    let echo = Router::new().route(
        "/v1/chat/completions",
        post(|axum::Json(body): axum::Json<Value>| async move {
            let text = body["messages"][0]["content"].clone();
            let chunk = |delta: Value| json!({"id": "up", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": delta}]});
            sse([chunk(json!({"content": text})), chunk(json!({}))])
        }),
    );
    let config = format!(
        "hide_secrets = true\n[providers.down]\nbase_url = \"{}\"\n[providers.echo]\nbase_url = \"{}\"\n\
         [aliases]\nboth = [\"down/m\", \"echo/m\"]\n[database]\nkeep_days_body = {keep_days_body}\n",
        serve(down).await,
        serve(echo).await
    );
    Setup::new((), temp_dir(), &config).await
}

/// Streams a message with the secret through the alias; the store and the ID of the record.
async fn ask(setup: Setup<()>) -> (Store, i64) {
    let body = json!({"model": "both", "stream": true, "messages": [{"role": "user", "content": format!("key {}", secret())}]});
    let response = setup.post(None, &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(common::text(response).await.contains(&secret()));
    let store = setup.store.clone();
    let records = setup.records().await;
    assert_eq!((records.len(), records[0].attempts), (1, 2));
    let (id, _) = store.recent(1).await.unwrap()[0];
    (store, id)
}

async fn body(store: &Store, request: i64, attempt: u32, answer: bool) -> String {
    let place = Place {
        request,
        attempt,
        exchange: 0,
        answer,
    };
    String::from_utf8(store.body(place).await.unwrap()).unwrap()
}

#[tokio::test]
async fn each_attempt_and_the_bodies_on_both_sides_are_kept() {
    let (store, id) = ask(gateway(7).await).await;

    let attempts: Vec<_> = (store.attempts(id).await.unwrap().into_iter())
        .map(|a| (a.provider.to_string(), a.status, a.error))
        .collect();
    assert_eq!(
        attempts,
        [
            ("down".into(), 500, Some("overloaded".into())),
            ("echo".into(), 200, None)
        ]
    );

    // The consumer's side has the secret, as it was sent and as it came back.
    let sent: Value = serde_json::from_str(&body(&store, id, 0, false).await).unwrap();
    assert_eq!(sent["model"], "both");
    assert!(sent["messages"][0]["content"].as_str().unwrap().contains(&secret()));
    let got = body(&store, id, 0, true).await;
    let chunks: Vec<Value> = got.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(chunks[0]["choices"][0]["delta"]["content"], format!("key {}", secret()));

    // The providers' side has only the placeholder, as slopfarm spelled the requests and
    // as the bytes of the answers came.
    for attempt in [1, 2] {
        let sent = body(&store, id, attempt, false).await;
        assert!(sent.contains("\"model\":\"m\"") && !sent.contains(&secret()), "{sent}");
    }
    assert_eq!(
        body(&store, id, 1, true).await,
        r#"{"error":{"message":"overloaded","type":"server_error"}}"#
    );
    let streamed = body(&store, id, 2, true).await;
    assert!(
        streamed.starts_with("data: {") && streamed.ends_with("data: [DONE]\n\n"),
        "{streamed}"
    );
    assert!(!streamed.contains(&secret()));

    let usage = store.body_usage().await.unwrap();
    assert_eq!(usage.requests, 1);
    assert!(usage.stored > 0 && usage.size > usage.stored);
}

#[tokio::test]
async fn without_bodies_the_attempts_are_kept() {
    let (store, id) = ask(gateway(0).await).await;
    assert_eq!(store.attempts(id).await.unwrap().len(), 2);
    assert!(store.bodies(id).await.unwrap().is_empty());
}
