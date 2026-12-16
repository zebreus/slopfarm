//! The client against a local mock of an OpenAI-compatible server.

mod common;

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{any, get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::StreamExt;
use serde_json::{Value, json};
use slopfarm_types::{CompletionRequest, FinishReason, Prompt};
use slopfarm_upstream::{Capabilities, Client, Dialect, Error, Exchange, Feature, SignIn, Tape, Tokens, Web};
use tokio::sync::mpsc;

use common::{chat, chunk, connect, event_stream, request, serve, sse};

#[tokio::test]
async fn send_posts_json_with_credentials() {
    let client = connect(chat(post(|headers: HeaderMap, body: axum::Json<Value>| async move {
        assert_eq!(headers[header::AUTHORIZATION], "Bearer sk-test");
        assert_eq!(headers["x-title"], "slopfarm");
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        assert!(headers[header::USER_AGENT].to_str().unwrap().starts_with("slopfarm/"));
        for session in ["x-opencode-session", "x-session-id", "x-session-affinity"] {
            assert!(
                headers.get(session).is_none(),
                "only providers that route by it get one"
            );
        }
        assert_eq!(
            *body,
            json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]})
        );
        axum::Json(json!({
            "id": "x", "object": "chat.completion", "created": 1, "model": "m-2025",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "hello"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4}
        }))
    })))
    .await;

    let client = client
        .api_key("sk-test")
        .unwrap()
        .header("x-title", "slopfarm")
        .unwrap();
    assert!(!format!("{client:?}").contains("sk-test"), "Debug leaves out the key");
    let completion = client.send(&request()).await.unwrap();
    assert_eq!(completion.model, "m-2025");
    assert_eq!(completion.choices[0].finish_reason, Some(FinishReason::Stop));
    assert_eq!(completion.usage.unwrap().total_tokens, 4);
}

#[tokio::test]
async fn opencode_gets_one_session_per_start() {
    let sessions = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = std::sync::Arc::clone(&sessions);
    let client = connect(chat(post(move |headers: HeaderMap| async move {
        let session = headers["x-opencode-session"].to_str().unwrap().to_owned();
        seen.lock().unwrap().push(session);
        sse([format!("data: {}\n\n", chunk("ok")), "data: [DONE]\n\n".into()])
    })))
    .await;
    let client = client.with_dialect(Dialect::OpenCode);
    let chat = |messages: Value, more: Value| {
        let mut request = json!({"model": "m", "messages": messages});
        request
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        serde_json::from_value::<slopfarm_types::ChatRequest>(request).unwrap()
    };
    let system = json!({"role": "system", "content": "be brief"});
    let user = |text: &str| json!({"role": "user", "content": text});
    let tools = json!({"tools": [{"type": "function", "function": {"name": "read"}}]});
    let requests = [
        chat(json!([system, user("hi")]), json!({})),
        chat(
            json!([system, user("hi"), {"role": "assistant", "content": "hello"}, user("more")]),
            json!({}),
        ),
        chat(json!([system, user("else")]), json!({"prompt_cache_key": "other"})),
        chat(
            json!([{"role": "system", "content": "be thorough"}, user("hi")]),
            json!({}),
        ),
        chat(json!([system, user("hi")]), tools),
        chat(
            json!([system, {"role": "system", "content": "in project x"}, user("hi")]),
            json!({}),
        ),
        chat(json!([user("hi")]), json!({})),
        chat(json!([user("else")]), json!({})),
    ];
    for mut request in requests {
        client.stream(&mut request).await.unwrap().count().await;
    }
    let sessions = sessions.lock().unwrap();
    assert_eq!(sessions[0], sessions[1], "later turns of a conversation");
    assert_eq!(
        sessions[0], sessions[2],
        "another conversation that starts the same, whatever its prompt_cache_key"
    );
    assert_ne!(sessions[0], sessions[3], "another system prompt");
    assert_ne!(sessions[0], sessions[4], "other tools");
    assert_eq!(sessions[0], sessions[5], "a second system message, as for a project");
    assert_ne!(sessions[6], sessions[7], "conversations without a system prompt");
}

#[tokio::test]
async fn stream_yields_each_chunk_as_soon_as_it_arrives() {
    let (tx, rx) = mpsc::channel::<String>(1);
    let rx = std::sync::Arc::new(std::sync::Mutex::new(Some(rx)));
    let client = connect(chat(post(move |body: axum::Json<Value>| {
        assert_eq!(body["stream"], true);
        let rx = rx.lock().unwrap().take().unwrap();
        let events = tokio_stream(rx).map(|e| Ok::<_, Infallible>(Bytes::from(e)));
        async move { event_stream(events) }
    })))
    .await;

    let mut chunks = client.stream(&mut request()).await.unwrap();
    for word in ["Hel", "lo"] {
        // The server sends the next event only after the client has read this one,
        // so any buffering in the client would hang here.
        tx.send(format!("data: {}\n\n", chunk(word))).await.unwrap();
        let next = tokio::time::timeout(Duration::from_secs(5), chunks.next())
            .await
            .expect("chunk arrives");
        assert_eq!(next.unwrap().unwrap().choices[0].delta.content.as_deref(), Some(word));
    }
    tx.send("data: [DONE]\n\n".into()).await.unwrap();
    assert!(chunks.next().await.is_none());
    assert!(chunks.next().await.is_none());
}

/// A stream of the values that `rx` receives.
fn tokio_stream<T: Send + 'static>(rx: mpsc::Receiver<T>) -> impl futures_util::Stream<Item = T> {
    futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|v| (v, rx)) })
}

#[tokio::test]
async fn stream_survives_awkward_framing() {
    let first = format!(
        "\u{feff}: keep-alive\r\n\r\nevent: message\r\ndata: {}\r\n\r\n",
        chunk("a")
    );
    // A JSON document may span data lines; the line feed that joins them is whitespace.
    let second = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\n\ndata:\"delta\":{\"content\":\"b\"}}]}\n\n"
        .replace("\n\ndata:", "\ndata:");
    let body = format!("{first}{second}data: [DONE]\n\n");
    // One character per frame.
    let pieces: Vec<String> = body.chars().map(String::from).collect();
    let client = connect(chat(post(move || async move { sse(pieces) }))).await;

    let tape = Tape::default();
    let chunks: Vec<_> = (client.with_tape(Some(tape.clone())))
        .stream(&mut request())
        .await
        .unwrap()
        .collect()
        .await;
    let contents: Vec<_> = chunks
        .into_iter()
        .map(|c| c.unwrap().choices[0].delta.content.clone().unwrap())
        .collect();
    assert_eq!(contents, ["a", "b"]);
    // The tape has the bytes as they came, whatever the decoder made of them.
    let [Exchange { request, response }] = &tape.take()[..] else {
        panic!("one exchange")
    };
    assert_eq!(serde_json::from_slice::<Value>(request).unwrap()["stream"], true);
    assert_eq!(String::from_utf8_lossy(response), body);
}

#[tokio::test]
async fn stream_ends_without_done() {
    let client = connect(chat(post(|| async { sse([format!("data: {}\n\n", chunk("x"))]) }))).await;
    let chunks: Vec<_> = client.stream(&mut request()).await.unwrap().collect().await;
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].is_ok());
}

#[tokio::test]
async fn error_status_keeps_status_and_message() {
    let client = connect(chat(post(|| async {
        let body = json!({"error": {"message": "slow down", "type": "rate_limit_error", "code": "rate_limit"}});
        (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, "7")],
            axum::Json(body),
        )
    })))
    .await;
    for result in [
        client.send(&request()).await.err(),
        client.stream(&mut request()).await.err(),
    ] {
        let Some(Error::Api {
            status,
            body,
            retry_after,
        }) = result
        else {
            panic!("expected an API error")
        };
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(retry_after, Some(std::time::Duration::from_secs(7)));
        assert_eq!(body.message, "slow down");
        assert_eq!(body.kind.as_deref(), Some("rate_limit_error"));
    }
}

#[tokio::test]
async fn error_status_with_text_body() {
    let client = connect(chat(post(|| async {
        (StatusCode::BAD_GATEWAY, "<html>bad gateway</html>")
    })))
    .await;
    let tape = Tape::default();
    let client = client.with_tape(Some(tape.clone()));
    let Err(Error::Api { status, body, .. }) = client.send(&request()).await else {
        panic!()
    };
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body.message, "<html>bad gateway</html>");
    assert_eq!(tape.take()[0].response, b"<html>bad gateway</html>");
}

#[tokio::test]
async fn error_events_end_the_stream() {
    let client = connect(
        Router::new()
            .route(
                "/v1/chat/completions",
                post(|| async {
                    sse([
                        format!("data: {}\n\n", chunk("x")),
                        "data: {\"error\": {\"message\": \"overloaded\", \"type\": \"server_error\"}}\n\n".into(),
                        "data: never\n\n".into(),
                    ])
                }),
            )
            .route(
                "/v1/completions",
                post(|| async { sse(["event: error\ndata: {\"message\": \"boom\"}\n\n"]) }),
            ),
    )
    .await;

    let chunks: Vec<_> = client.stream(&mut request()).await.unwrap().collect().await;
    assert_eq!(chunks.len(), 2);
    assert!(matches!(&chunks[1], Err(Error::Reported(body)) if body.message == "overloaded"));

    let mut request = CompletionRequest {
        model: "m".into(),
        prompt: Some(Prompt::Text("p".into())),
        ..Default::default()
    };
    let chunks: Vec<_> = client.stream(&mut request).await.unwrap().collect().await;
    assert!(matches!(&chunks[..], [Err(Error::Reported(body))] if body.message == "boom"));
}

#[tokio::test]
async fn ordinary_chunks_may_mention_errors() {
    let event = format!("data: {}\n\ndata: [DONE]\n\n", chunk("\"error\""));
    let client = connect(chat(post(move || async move { sse([event]) }))).await;
    let chunks: Vec<_> = client.stream(&mut request()).await.unwrap().collect().await;
    assert_eq!(
        chunks[0].as_ref().unwrap().choices[0].delta.content.as_deref(),
        Some("\"error\"")
    );
}

#[tokio::test]
async fn truncated_stream_is_an_error() {
    let client = connect(chat(post(|| async {
        let first = futures_util::stream::iter([Ok(Bytes::from(format!("data: {}\n\n", chunk("x"))))]);
        let lost = futures_util::stream::once(async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Err(std::io::Error::other("connection lost"))
        });
        Body::from_stream(first.chain(lost))
    })))
    .await;
    let chunks: Vec<_> = client.stream(&mut request()).await.unwrap().collect().await;
    assert!(chunks[0].is_ok());
    assert!(matches!(chunks.last(), Some(Err(Error::Body(_)))), "{chunks:?}");
}

#[tokio::test]
async fn legacy_completion_streams() {
    let client = connect(Router::new().route(
        "/v1/completions",
        post(|body: axum::Json<Value>| async move {
            assert_eq!(body["suffix"], "}");
            sse([
                "data: {\"id\":\"1\",\"object\":\"text_completion\",\"choices\":[{\"index\":0,\"text\":\" x\"}]}\n\n",
                "data: {\"id\":\"1\",\"choices\":[],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":1,\"total_tokens\":3}}\n\n",
                "data: [DONE]\n\n",
            ])
        }),
    ))
    .await;
    let mut request = CompletionRequest {
        model: "m".into(),
        prompt: Some(Prompt::Text("{".into())),
        suffix: Some("}".into()),
        ..Default::default()
    };
    let chunks: Vec<_> = client.stream(&mut request).await.unwrap().collect().await;
    assert_eq!(chunks[0].as_ref().unwrap().choices[0].text, " x");
    assert_eq!(chunks[1].as_ref().unwrap().usage.as_ref().unwrap().total_tokens, 3);
}

#[tokio::test]
async fn models_are_listed() {
    let base = serve(Router::new().route(
        "/v1/models",
        get(|| async {
            axum::Json(json!({"object": "list", "data": [{"id": "a", "object": "model", "owned_by": "me"}]}))
        }),
    ))
    .await;
    let models = Client::new(&format!("{base}/")).unwrap().models().await.unwrap();
    assert_eq!(models.data[0].id, "a");
}

#[tokio::test]
async fn unreachable_endpoint() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let result = Client::new(&format!("http://{addr}/v1"))
        .unwrap()
        .send(&request())
        .await;
    assert!(matches!(result, Err(Error::Request(_))));
    let error = result.unwrap_err().to_string();
    assert!(error.contains("refused"), "the error says why: {error}");
}

/// A GET to the web follows redirects, with its headers only within the origin, and gives
/// up on a body that stalls.
#[tokio::test]
async fn web_requests_follow_redirects_and_give_up_on_stalled_bodies() {
    let stalled = || async { Body::from_stream(futures_util::stream::pending::<Result<Bytes, Infallible>>()) };
    let key = |headers: HeaderMap| async move { format!("{:?}", headers.get("x-api-key")) };
    let elsewhere = serve(Router::new().route("/v1/key", get(key))).await;
    let away = format!("{elsewhere}/key");
    let app = Router::new()
        .route(
            "/v1/moved",
            get(|| async { axum::response::Redirect::temporary("key") }),
        )
        .route("/v1/key", get(key))
        .route(
            "/v1/away",
            get(move || async move { axum::response::Redirect::temporary(&away) }),
        )
        .route("/v1/stalled", get(stalled));
    let base = serve(app).await;
    let web = Web::default();
    let key = async |path: &str| {
        let url = format!("{base}/{path}");
        let answer = web.get(&url, &[("x-api-key", "k")], 100, Duration::from_secs(5));
        answer.await.unwrap().into_body()
    };
    assert_eq!(key("moved").await, r#"Some("k")"#);
    assert_eq!(key("away").await, "None", "the key stays with its origin");
    let stalled = web
        .get(&format!("{base}/stalled"), &[], 100, Duration::from_millis(200))
        .await;
    assert!(matches!(stalled, Err(Error::Timeout)), "{stalled:?}");
}

/// A client for the URLs that consumers give reaches only public addresses and the
/// networks it is given, whatever a name resolves to and wherever a redirect leads.
#[tokio::test]
async fn web_requests_of_consumers_reach_no_private_addresses() {
    let app = Router::new().route("/v1/a", get(|| async { "a" }));
    let base = serve(app).await;
    let port = base.trim_end_matches("/v1").rsplit(':').next().unwrap().to_owned();
    let v6 = format!("http://[::1]:{port}/v1/a");
    let away = serve(Router::new().route(
        "/v1/away",
        get(move || async move { axum::response::Redirect::temporary(&v6) }),
    ));
    let away = format!("{}/away", away.await);
    let (public, loopback) = (
        Web::public(Vec::new()),
        Web::public(vec!["127.0.0.0/8".parse().unwrap()]),
    );
    let fetch = async |web: &Web, url: &str| web.get(url, &[], 100, Duration::from_secs(5)).await;
    assert_eq!(fetch(&loopback, &format!("{base}/a")).await.unwrap().into_body(), "a");
    for (web, url) in [
        (&public, format!("{base}/a")),
        (&public, format!("http://localhost:{port}/v1/a")),
        (&loopback, away),
    ] {
        let refused = fetch(web, &url).await;
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.to_string().contains("no public address")),
            "{url}: {refused:?}"
        );
    }
}

#[test]
fn invalid_configuration() {
    assert!(matches!(Client::new("not a url"), Err(Error::Config(_))));
    assert!(matches!(Client::new("ftp://example.com"), Err(Error::Config(_))));
    assert!(matches!(
        Client::new("https://example.com/v1?x=1"),
        Err(Error::Config(_))
    ));
    assert!(
        Client::new("https://example.com/v1")
            .unwrap()
            .api_key("bad\nkey")
            .is_err()
    );
}

#[tokio::test]
async fn stored_completions_pass_through() {
    let client = connect(Router::new().route(
        "/v1/chat/completions/{*rest}",
        any(|method: Method, uri: axum::http::Uri, body: Bytes| async move {
            axum::Json(
                json!({"method": method.as_str(), "uri": uri.to_string(), "body": String::from_utf8_lossy(&body)}),
            )
        }),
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
    let client = connect(chat(post(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async { "{}" }
    })))
    .await;
    let client = client.with_capabilities(Capabilities::without([Feature::Logprobs, Feature::Streaming]));
    let mut asking = request();
    asking.logprobs = Some(true);
    assert!(matches!(
        client.send(&asking).await,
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

// Codex: the client against a mock of its backend, and the sign-in against a mock of
// OpenAI's.

/// An access token of the account `acct-1`, unsigned.
fn access(exp: u64) -> String {
    let claims = json!({"exp": exp, "https://api.openai.com/auth": {"chatgpt_account_id": "acct-1"}});
    format!("e30.{}.", URL_SAFE_NO_PAD.encode(claims.to_string()))
}

fn event(value: Value) -> String {
    format!("event: {}\ndata: {value}\n\n", value["type"].as_str().unwrap())
}

#[tokio::test]
async fn a_chat_streams_from_the_responses_api() {
    let token = access(1_900_000_000);
    let expected = format!("Bearer {token}");
    let router = Router::new()
        .route(
            "/backend-api/codex/responses",
            post(move |headers: HeaderMap, body: axum::Json<Value>| async move {
                let Some(authorization) = headers.get(header::AUTHORIZATION) else {
                    return StatusCode::UNAUTHORIZED.into_response();
                };
                assert_eq!(authorization, &expected);
                assert_eq!(headers["chatgpt-account-id"], "acct-1");
                assert_eq!(body["input"][0]["content"][0], json!({"type": "input_text", "text": "hi"}));
                assert_eq!((&body["store"], &body["stream"]), (&json!(false), &json!(true)));
                sse([
                    event(json!({"type": "response.created", "response": {"id": "resp_1", "created_at": 1, "model": "m"}})),
                    event(json!({"type": "response.output_text.delta", "delta": "hello"})),
                    event(json!({"type": "response.completed", "response": {"usage": {
                        "input_tokens": 3, "output_tokens": 1, "total_tokens": 4}}})),
                ])
                .into_response()
            }),
        )
        .route(
            "/backend-api/codex/models",
            get(|| async { axum::Json(json!({"models": [{"slug": "m", "visibility": "list"}]})) }),
        )
        .route(
            "/backend-api/wham/usage",
            get(|| async {
                axum::Json(json!({"rate_limit": {"allowed": true, "limit_reached": false, "primary_window":
                    {"used_percent": 25, "limit_window_seconds": 604_800, "reset_at": 1_900_000_000}}}))
            }),
        );
    let base = serve(router).await.replace("/v1", "/backend-api/codex");
    let sign_in = json!({"tokens": {"access_token": token, "refresh_token": "r"}}).to_string();
    let client = Client::new(&base)
        .unwrap()
        .with_dialect(Dialect::Codex)
        .api_key(&sign_in)
        .unwrap();

    let chunks: Vec<_> = client.stream(&mut request()).await.unwrap().collect().await;
    let chunks: Vec<_> = chunks.into_iter().map(Result::unwrap).collect();
    let text: String = (chunks.iter())
        .filter_map(|c| c.choices.first()?.delta.content.clone())
        .collect();
    assert_eq!((text.as_str(), chunks[0].id.as_str()), ("hello", "resp_1"));
    assert_eq!(chunks.last().unwrap().usage.as_ref().unwrap().total_tokens, 4);

    assert_eq!(client.models().await.unwrap().data[0].id, "m");
    let windows = client.quota(None).await.unwrap().unwrap();
    assert_eq!((windows[0].name.as_str(), windows[0].used), ("week", 0.25));

    let unsigned = Client::new(&base)
        .unwrap()
        .with_dialect(Dialect::Codex)
        .api_key("{}")
        .unwrap();
    let refused = unsigned.stream(&mut request()).await.err().unwrap();
    assert!(
        matches!(
            refused,
            Error::Api {
                status: StatusCode::UNAUTHORIZED,
                ..
            }
        ),
        "a client without a key sends none"
    );
    assert!(
        Client::new(&base)
            .unwrap()
            .with_dialect(Dialect::Codex)
            .api_key("sk-1")
            .is_err()
    );
}

#[tokio::test]
async fn a_device_code_signs_in_and_tokens_are_refreshed() {
    let polls = Arc::new(Mutex::new(0));
    let polled = polls.clone();
    let router = Router::new()
        .route(
            "/api/accounts/deviceauth/usercode",
            post(|body: axum::Json<Value>| async move {
                assert_eq!(body["client_id"], "app_EMoamEEZ73f0CkXaXp7hrann");
                axum::Json(json!({"device_auth_id": "dev-1", "user_code": "ABCD-1234", "interval": "1"}))
            }),
        )
        .route(
            "/api/accounts/deviceauth/token",
            post(move |body: axum::Json<Value>| async move {
                assert_eq!(*body, json!({"device_auth_id": "dev-1", "user_code": "ABCD-1234"}));
                let mut polls = polled.lock().unwrap();
                *polls += 1;
                match *polls {
                    1 => StatusCode::FORBIDDEN.into_response(),
                    _ => axum::Json(json!({"authorization_code": "code-1", "code_challenge": "c",
                        "code_verifier": "verifier-1"}))
                    .into_response(),
                }
            }),
        )
        .route(
            "/oauth/token",
            post(|headers: HeaderMap, body: String| async move {
                let tokens = match headers[header::CONTENT_TYPE].to_str().unwrap() {
                    "application/x-www-form-urlencoded" => {
                        assert!(body.contains("grant_type=authorization_code&client_id=app_EMoamEEZ73f0CkXaXp7hrann"));
                        assert!(body.contains("code=code-1") && body.contains("code_verifier=verifier-1"));
                        assert!(body.contains("redirect_uri=http%3A%2F%2F"));
                        json!({"id_token": "id-1", "access_token": "access-1", "refresh_token": "refresh-1"})
                    }
                    _ => {
                        let body: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(
                            (&body["grant_type"], &body["refresh_token"]),
                            (&json!("refresh_token"), &json!("refresh-1"))
                        );
                        json!({"access_token": "access-2", "refresh_token": "refresh-2"})
                    }
                };
                axum::Json(tokens)
            }),
        );
    let issuer = serve(router).await.replace("/v1", "");
    let web = Web::default();

    let device = web.device_code(&issuer).await.unwrap();
    assert_eq!(
        (device.code.as_str(), device.url.clone()),
        ("ABCD-1234", format!("{issuer}/codex/device"))
    );
    let tokens = web.signed_in(&issuer, &device).await.unwrap();
    assert_eq!(*polls.lock().unwrap(), 2, "once before the user entered the code");
    let refreshed = web.refresh(&issuer, &tokens).await.unwrap();
    let expected = Tokens {
        id_token: Some("id-1".into()),
        access_token: "access-2".into(),
        refresh_token: "refresh-2".into(),
    };
    assert!(refreshed == expected, "the issuer left out the id token, which stays");

    let file = serde_json::to_string(&SignIn {
        tokens: Some(refreshed),
    })
    .unwrap();
    let read: SignIn = serde_json::from_str(&file).unwrap();
    assert!(read.tokens == Some(expected));
}
