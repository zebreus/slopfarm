//! The gateway in front of a provider that misbehaves in every way the model name
//! asks for, with a real journal behind it.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use slopfarm_core::{Config, Gateway, Record, Source, Store};
use tower::ServiceExt;

/// The mock provider's state.
#[derive(Clone, Default)]
struct Mock {
    /// The key the provider accepts.
    key: Arc<Mutex<String>>,
    /// The URIs of stored-completion requests.
    stored: Arc<Mutex<Vec<String>>>,
    next_id: Arc<AtomicU32>,
}

fn events(events: Vec<Value>) -> Response {
    let body = events.iter().map(|e| format!("data: {e}\n\n")).collect::<String>() + "data: [DONE]\n\n";
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn stream_of(
    first: Value,
    then: impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send + 'static,
) -> Response {
    let first = futures_util::stream::iter([Ok(Bytes::from(format!("data: {first}\n\n")))]);
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(first.chain(then)),
    )
        .into_response()
}

fn delta(id: &str, index: u32, delta: Value) -> Value {
    json!({"id": id, "object": "chat.completion.chunk", "created": 1, "model": "m",
           "choices": [{"index": index, "delta": delta}]})
}

impl Mock {
    async fn chat(self, headers: HeaderMap, body: Value) -> Response {
        let key = self.key.lock().unwrap().clone();
        if headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some(&format!("Bearer {key}")) {
            return (
                StatusCode::UNAUTHORIZED,
                axum::Json(json!({"error": {"message": "invalid key"}})),
            )
                .into_response();
        }
        let model = body["model"].as_str().unwrap_or_default().to_owned();
        let stream = body["stream"] == true;
        let id = format!("chatcmpl-{}", self.next_id.fetch_add(1, Ordering::SeqCst));
        let usage = json!({"prompt_tokens": 5, "completion_tokens": 7, "total_tokens": 12});
        match (model.as_str(), stream) {
            ("slow", _) | ("stall", false) => std::future::pending().await,
            ("busy", _) => (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, "30")],
                axum::Json(json!({"error": {"message": "slow down", "type": "rate_limit_error"}})),
            )
                .into_response(),
            ("moved", _) => (
                StatusCode::MOVED_PERMANENTLY,
                [(header::LOCATION, "https://elsewhere.example/v1")],
            )
                .into_response(),
            ("azure", true) => events(vec![
                json!({"id": "", "object": "", "created": 0, "model": "", "choices": [],
                       "prompt_filter_results": [{"prompt_index": 0, "content_filter_results": {"hate": {"filtered": false, "severity": "safe"}}}]}),
                delta(&id, 0, json!({"role": "assistant", "content": "Hi"})),
                json!({"id": id, "choices": [], "usage": usage}),
            ]),
            ("invalid", _) => (
                StatusCode::BAD_REQUEST,
                axum::Json(
                    json!({"error": {"message": "messages must not be empty", "type": "invalid_request_error"}}),
                ),
            )
                .into_response(),
            ("refuse", false) | ("whole", _) => axum::Json(json!({
                "id": id, "object": "chat.completion", "created": 1, "model": model, "usage": usage,
                "choices": [{"index": 0, "finish_reason": "content_filter",
                             "message": {"role": "assistant", "content": null, "refusal": "I can't help with that."}}]
            }))
            .into_response(),
            ("refuse", true) => events(vec![
                delta(&id, 0, json!({"role": "assistant", "refusal": ""})),
                delta(&id, 0, json!({"refusal": "I can't help with that."})),
                json!({"id": id, "choices": [{"index": 0, "delta": {}, "finish_reason": "content_filter"}]}),
                json!({"id": id, "choices": [], "usage": usage}),
            ]),
            ("tools", true) => events(vec![
                delta(
                    &id,
                    0,
                    json!({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_a", "type": "function", "function": {"name": "weather", "arguments": ""}}]}),
                ),
                delta(&id, 1, json!({"role": "assistant", "content": "Second "})),
                delta(
                    &id,
                    0,
                    json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"city\":"}}]}),
                ),
                delta(&id, 1, json!({"content": "answer"})),
                delta(
                    &id,
                    0,
                    json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"Berlin\"}"}}]}),
                ),
                json!({"id": id, "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}, {"index": 1, "delta": {}, "finish_reason": "stop"}]}),
                json!({"id": id, "choices": [], "usage": usage}),
            ]),
            ("usage-everywhere", true) => events(
                (1..=3)
                    .map(|n| {
                        let mut chunk = delta(&id, 0, json!({"content": "x"}));
                        chunk["usage"] = json!({"prompt_tokens": 5, "completion_tokens": n, "total_tokens": 5 + n});
                        chunk
                    })
                    .collect(),
            ),
            ("stall", true) => stream_of(
                delta(&id, 0, json!({"content": "and then"})),
                futures_util::stream::pending(),
            ),
            ("broken", true) => stream_of(
                delta(&id, 0, json!({"content": "and then"})),
                futures_util::stream::once(async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Err(std::io::Error::other("cable cut"))
                }),
            ),
            ("fail-midway", true) => events(vec![
                delta(&id, 0, json!({"content": "and then"})),
                json!({"error": {"message": "the model crashed", "type": "server_error"}}),
            ]),
            (_, false) => axum::Json(json!({
                "id": id, "object": "chat.completion", "created": 1, "model": model, "usage": usage,
                "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "Hello"}}]
            }))
            .into_response(),
            (_, true) => {
                let mut all = vec![
                    delta(&id, 0, json!({"role": "assistant", "content": "Hel"})),
                    delta(&id, 0, json!({"content": "lo"})),
                ];
                if body["stream_options"]["include_usage"] == true {
                    all.push(json!({"id": id, "choices": [], "usage": usage}));
                }
                events(all)
            }
        }
    }

    fn router(self) -> Router {
        let chat = self.clone();
        let stored = self.clone();
        let list = self;
        Router::new()
            .route("/v1/chat/completions", post(move |h: HeaderMap, b: axum::Json<Value>| chat.clone().chat(h, b.0)).get(
                move |uri: Uri| {
                    list.stored.lock().unwrap().push(uri.to_string());
                    async { axum::Json(json!({"object": "list", "data": []})) }
                },
            ))
            .route(
                "/v1/chat/completions/{*rest}",
                any(move |method: Method, uri: Uri| {
                    stored.stored.lock().unwrap().push(format!("{method} {uri}"));
                    async move { axum::Json(json!({"id": uri.path().rsplit('/').next(), "object": "chat.completion"})) }
                }),
            )
            .route(
                "/v1/models",
                get(|| async { axum::Json(json!({"object": "list", "data": [{"id": "ok", "object": "model", "owned_by": "mock"}, {"id": "refuse", "object": "model"}]})) }),
            )
    }
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}/v1")
}

fn temp_dir() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "slopfarm-resilience-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Setup {
    api: Router,
    store: Store,
    writer: tokio::task::JoinHandle<()>,
    mock: Mock,
    dir: PathBuf,
}

impl Setup {
    /// A gateway in front of the mock; `$DIR` in `extra` names a fresh directory.
    async fn new(extra: &str) -> Self {
        let mock = Mock::default();
        *mock.key.lock().unwrap() = "k1".into();
        let base = serve(mock.clone().router()).await;
        let dir = temp_dir();
        std::fs::write(dir.join("upstream.key"), "k1").unwrap();
        let config = format!(
            "[providers.mock]\nbase_url = \"{base}\"\napi_key_file = \"$DIR/upstream.key\"\ntimeout = 1\nidle_timeout = 1\n\
             [providers.down]\nbase_url = \"http://127.0.0.1:9/v1\"\n\
             [aliases]\nfast = \"mock/ok\"\nresilient = [\"down/x\", \"mock/slow\", \"mock/busy\", \"mock/ok\"]\n\
             picky = [\"mock/invalid\", \"mock/ok\"]\n{extra}"
        )
        .replace("$DIR", &dir.display().to_string());
        let config = Config::parse(&config, Source::Builtin).unwrap();
        let store = Store::open(&dir.join("journal.db")).await.unwrap();
        let (journal, writer) = store.journal(None).unwrap();
        let gateway = Gateway::new(&config, journal, store.clone()).unwrap();
        Self {
            api: slopfarm_downstream::router(gateway),
            store,
            writer: tokio::spawn(writer),
            mock,
            dir,
        }
    }

    async fn send(&self, method: Method, path: &str, key: Option<&str>, body: Option<Value>) -> Response {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(key) = key {
            request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        let body = body.map_or(Body::empty(), |b| Body::from(b.to_string()));
        self.api.clone().oneshot(request.body(body).unwrap()).await.unwrap()
    }

    async fn chat(&self, key: Option<&str>, model: &str, stream: bool) -> Response {
        let body = json!({"model": model, "stream": stream, "messages": [{"role": "user", "content": "hi"}]});
        self.send(Method::POST, "/v1/chat/completions", key, Some(body)).await
    }

    /// Stops the gateway and returns the journal, oldest record first.
    async fn records(self) -> Vec<Record> {
        drop(self.api);
        self.writer.await.unwrap();
        let mut records = self.store.recent(1000).await.unwrap();
        records.reverse();
        records
    }
}

async fn text(response: Response) -> String {
    String::from_utf8(response.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

async fn json_body(response: Response) -> Value {
    serde_json::from_str(&text(response).await).unwrap()
}

/// The data of each server-sent event.
fn events_of(body: &str) -> Vec<&str> {
    body.split_terminator("\n\n")
        .filter_map(|e| e.strip_prefix("data: "))
        .collect()
}

#[tokio::test]
async fn refusals_pass_through() {
    let setup = Setup::new("").await;
    let body = json_body(setup.chat(None, "mock/refuse", false).await).await;
    assert_eq!(body["choices"][0]["message"]["refusal"], "I can't help with that.");
    assert_eq!(body["choices"][0]["finish_reason"], "content_filter");

    let body = text(setup.chat(None, "mock/refuse", true).await).await;
    let events = events_of(&body);
    assert!(events[1].contains(r#""refusal":"I can't help with that.""#), "{body}");
    assert!(events[2].contains(r#""finish_reason":"content_filter""#));
    assert_eq!(events.last(), Some(&"[DONE]"));

    let records = setup.records().await;
    assert!(
        records
            .iter()
            .all(|r| r.status == 200 && r.completion_tokens == Some(7))
    );
}

#[tokio::test]
async fn interleaved_tool_calls_and_choices_stream_through_unchanged() {
    let setup = Setup::new("").await;
    let body = text(setup.chat(None, "mock/tools", true).await).await;
    let events = events_of(&body);
    assert_eq!(
        events.len(),
        7,
        "six chunks without the hidden usage chunk, then [DONE]: {body}"
    );
    let chunks: Vec<Value> = events[..6].iter().map(|e| serde_json::from_str(e).unwrap()).collect();
    assert_eq!(
        chunks[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
        "weather"
    );
    let arguments: String = chunks
        .iter()
        .filter_map(|c| c["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str())
        .collect();
    assert_eq!(arguments, r#"{"city":"Berlin"}"#);
    assert_eq!(chunks[1]["choices"][0]["index"], 1);
    assert_eq!(chunks[5]["choices"][1]["finish_reason"], "stop");
}

#[tokio::test]
async fn fallbacks_get_past_outages() {
    let setup = Setup::new("").await;
    for stream in [false, true] {
        let response = setup.chat(None, "resilient", stream).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(text(response).await.contains("Hel"));
    }
    let records = setup.records().await;
    for r in &records {
        // Unreachable, then too slow, then rate limited, then fine.
        assert_eq!(
            (r.status, r.attempts, &*r.provider, r.upstream_model.as_str()),
            (200, 4, "mock", "ok")
        );
    }
}

#[tokio::test]
async fn consumer_mistakes_do_not_fall_back() {
    let setup = Setup::new("").await;
    let response = setup.chat(None, "picky", false).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(response).await["error"]["message"],
        "messages must not be empty"
    );
    let records = setup.records().await;
    assert_eq!((records[0].status, records[0].attempts), (400, 1));
}

#[tokio::test]
async fn rate_limits_keep_retry_after() {
    let setup = Setup::new("").await;
    let response = setup.chat(None, "mock/busy", false).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()[header::RETRY_AFTER], "30");
    assert_eq!(json_body(response).await["error"]["type"], "rate_limit_error");
}

#[tokio::test]
async fn stalls_timeouts_and_broken_streams() {
    let setup = Setup::new("").await;

    // The stream starts, then the provider goes silent for longer than idle_timeout.
    let body = text(setup.chat(None, "mock/stall", true).await).await;
    let events = events_of(&body);
    assert!(events[0].contains("and then"));
    assert!(events[1].contains("the provider stopped sending"), "{body}");
    assert!(!body.contains("[DONE]"));

    let response = setup.chat(None, "mock/slow", false).await;
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    let response = setup.chat(None, "mock/slow", true).await;
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);

    let body = text(setup.chat(None, "mock/broken", true).await).await;
    assert!(
        events_of(&body)[1].contains("cannot read the upstream response"),
        "{body}"
    );

    let body = text(setup.chat(None, "mock/fail-midway", true).await).await;
    let error: Value = serde_json::from_str(events_of(&body)[1]).unwrap();
    assert_eq!(error["error"]["message"], "the model crashed");

    let statuses: Vec<_> = setup.records().await.iter().map(|r| r.status).collect();
    assert_eq!(statuses, [504, 504, 504, 502, 502]);
}

#[tokio::test]
async fn providers_that_ignore_the_stream_flag_still_stream() {
    let setup = Setup::new("").await;
    let body = text(setup.chat(None, "mock/whole", true).await).await;
    let events = events_of(&body);
    assert_eq!(events.len(), 2, "{body}");
    let chunk: Value = serde_json::from_str(events[0]).unwrap();
    assert_eq!(chunk["object"], "chat.completion.chunk");
    assert_eq!(chunk["choices"][0]["delta"]["refusal"], "I can't help with that.");
    assert_eq!(events[1], "[DONE]");
}

#[tokio::test]
async fn usage_in_every_chunk_is_hidden_but_recorded() {
    let setup = Setup::new("").await;
    let body = text(setup.chat(None, "mock/usage-everywhere", true).await).await;
    assert!(!body.contains("usage"), "{body}");
    assert_eq!(events_of(&body).len(), 4);
    let records = setup.records().await;
    assert_eq!(records[0].completion_tokens, Some(3), "the last report counts");
}

#[tokio::test]
async fn rotated_provider_keys_are_picked_up() {
    let setup = Setup::new("").await;
    assert_eq!(setup.chat(None, "mock/ok", false).await.status(), StatusCode::OK);

    // The provider now only takes k2, and the key file has it; the gateway has not
    // looked yet, so the first try fails and the gateway reads the file again.
    *setup.mock.key.lock().unwrap() = "k2".into();
    std::fs::write(setup.dir.join("upstream.key"), "k2\n").unwrap();
    assert_eq!(setup.chat(None, "mock/ok", true).await.status(), StatusCode::OK);

    // A key the provider revoked without a new one in the file.
    *setup.mock.key.lock().unwrap() = "k3".into();
    let response = setup.chat(None, "mock/ok", false).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(
        text(response)
            .await
            .contains("the provider rejected the gateway: invalid key")
    );
}

#[tokio::test]
async fn client_keys_are_created_rotated_restricted_and_expire() {
    let setup = Setup::new(
        "[clients.alice]\nkey_file = \"$DIR/keys/alice\"\nmodels = [\"fast\", \"mock/refuse*\"]\n\
         [clients.bob]\nkey_file = \"$DIR/keys/bob\"\n\
         [clients.carol]\nkey_file = \"$DIR/keys/carol\"\nexpires = 2000-01-01",
    )
    .await;
    let key = |name: &str| {
        std::fs::read_to_string(setup.dir.join("keys").join(name))
            .unwrap()
            .trim()
            .to_owned()
    };
    let (alice, bob) = (key("alice"), key("bob"));
    assert!(
        alice.starts_with("sf-") && alice != bob,
        "the gateway created fresh keys"
    );

    assert_eq!(setup.chat(None, "fast", false).await.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        setup.chat(Some("sf-guess"), "fast", false).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let response = setup.chat(Some(&key("carol")), "fast", false).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(json_body(response).await["error"]["message"], "the API key has expired");

    assert_eq!(setup.chat(Some(&alice), "fast", false).await.status(), StatusCode::OK);
    assert_eq!(
        setup.chat(Some(&alice), "mock/refuse", false).await.status(),
        StatusCode::OK
    );
    let response = setup.chat(Some(&alice), "mock/ok", false).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(json_body(response).await["error"]["type"], "permission_error");
    let models = json_body(setup.send(Method::GET, "/v1/models", Some(&alice), None).await).await;
    let ids: Vec<_> = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["fast", "mock/refuse"]);

    // Rotation: the old key stops working within a second, the new one works.
    std::fs::write(setup.dir.join("keys/bob"), "sf-rotated").unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(
        setup.chat(Some(&bob), "fast", false).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        setup.chat(Some("sf-rotated"), "fast", false).await.status(),
        StatusCode::OK
    );

    let clients: Vec<_> = setup
        .records()
        .await
        .into_iter()
        .map(|r| r.client.unwrap().to_string())
        .collect();
    assert_eq!(clients, ["alice", "alice", "bob"]);
}

#[tokio::test]
async fn models_can_be_looked_up_one_by_one() {
    let setup = Setup::new("").await;
    let model = json_body(setup.send(Method::GET, "/v1/models/mock/ok", None, None).await).await;
    assert_eq!(
        (model["id"].as_str(), model["owned_by"].as_str()),
        (Some("mock/ok"), Some("mock"))
    );
    let model = json_body(setup.send(Method::GET, "/v1/models/fast", None, None).await).await;
    assert_eq!(model["owned_by"], "slopfarm");
    for missing in ["/v1/models/mock/nope", "/v1/models/nope/x", "/v1/models/gpt-5"] {
        let response = setup.send(Method::GET, missing, None, None).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{missing}");
    }
}

#[tokio::test]
async fn stored_completions_go_to_the_provider_that_made_them() {
    let setup = Setup::new("[clients.alice]\nkey_file = \"$DIR/alice\"\n[clients.bob]\nkey_file = \"$DIR/bob\"").await;
    let key = |name: &str| std::fs::read_to_string(setup.dir.join(name)).unwrap().trim().to_owned();
    let (alice, bob) = (key("alice"), key("bob"));
    let completion = json_body(setup.chat(Some(&alice), "fast", false).await).await;
    let id = completion["id"].as_str().unwrap().to_owned();
    // The journal stores records asynchronously.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let path = format!("/v1/chat/completions/{id}/messages?limit=1");
    let response = setup.send(Method::GET, &path, Some(&alice), None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = setup
        .send(
            Method::DELETE,
            &format!("/v1/chat/completions/{id}"),
            Some(&alice),
            None,
        )
        .await;
    assert_eq!(json_body(response).await["id"], id.as_str());
    let seen = setup.mock.stored.lock().unwrap().clone();
    assert_eq!(
        seen,
        [
            format!("GET /v1/chat/completions/{id}/messages?limit=1"),
            format!("DELETE /v1/chat/completions/{id}")
        ]
    );

    // Other clients cannot tell it exists; unknown IDs are unknown.
    let response = setup
        .send(Method::GET, &format!("/v1/chat/completions/{id}"), Some(&bob), None)
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = setup
        .send(Method::GET, "/v1/chat/completions/chatcmpl-nope", Some(&alice), None)
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    // The provider's list mixes all clients.
    let response = setup
        .send(Method::GET, "/v1/chat/completions?model=fast", Some(&alice), None)
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn stored_completions_can_be_listed_when_the_api_is_open() {
    let setup = Setup::new("").await;
    let response = setup
        .send(
            Method::GET,
            "/v1/chat/completions?limit=3&model=fast&order=desc",
            None,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        *setup.mock.stored.lock().unwrap(),
        ["/v1/chat/completions?limit=3&model=ok&order=desc"]
    );
    let response = setup.send(Method::GET, "/v1/chat/completions", None, None).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn consumers_that_leave_a_slow_request_are_recorded() {
    let setup = Setup::new("").await;
    let api = setup.api.clone();
    let body = json!({"model": "mock/slow", "messages": []}).to_string();
    let request = Request::post("/v1/chat/completions").body(Body::from(body)).unwrap();
    let waiting = tokio::spawn(api.oneshot(request));
    tokio::time::sleep(Duration::from_millis(200)).await;
    waiting.abort();
    let records = setup.records().await;
    assert_eq!(
        (records[0].status, records[0].error.as_deref()),
        (499, Some("the consumer went away"))
    );
}

#[tokio::test]
async fn wrong_methods_and_paths_get_openai_errors() {
    let setup = Setup::new("").await;
    let response = setup.send(Method::PUT, "/v1/chat/completions", None, None).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(json_body(response).await["error"]["type"], "invalid_request_error");
    let response = setup.send(Method::POST, "/v1/embeddings", None, Some(json!({}))).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = setup
        .send(
            Method::POST,
            "/v1/chat/completions",
            None,
            Some(json!({"messages": []})),
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        json_body(response).await["error"]["message"]
            .as_str()
            .unwrap()
            .contains("missing field `model`")
    );
}

#[tokio::test]
async fn old_records_are_pruned() {
    let dir = temp_dir();
    let store = Store::open(&dir.join("journal.db")).await.unwrap();
    let record = |age: Duration| Record {
        at: SystemTime::now() - age,
        client: None,
        endpoint: "/chat/completions".into(),
        model: format!("{}s old", age.as_secs()),
        provider: "p".into(),
        upstream_model: "m".into(),
        stream: false,
        status: 200,
        error: None,
        prompt_tokens: None,
        completion_tokens: None,
        cached_tokens: None,
        reasoning_tokens: None,
        ttft: None,
        duration: Duration::ZERO,
        attempts: 1,
        response_id: None,
    };
    let day = Duration::from_secs(86_400);
    let (journal, writer) = store.journal(None).unwrap();
    for age in [3 * day, day / 2, 2 * day] {
        journal.record(record(age));
    }
    drop(journal);
    writer.await;
    assert_eq!(store.recent(10).await.unwrap().len(), 3);

    let (journal, writer) = store.journal(Some(day)).unwrap();
    drop(journal);
    writer.await;
    let left: Vec<_> = store.recent(10).await.unwrap().into_iter().map(|r| r.model).collect();
    assert_eq!(left, ["43200s old"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn many_concurrent_streams() {
    let setup = Setup::new("").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(slopfarm_downstream::serve(
        listener,
        setup.api.clone(),
        std::future::pending(),
    ));

    let client = slopfarm_upstream::Client::new(&gateway).unwrap();
    let streams = (0..200).map(|_| {
        let client = client.clone();
        tokio::spawn(async move {
            let mut request = slopfarm_types::ChatRequest::new("fast", vec![slopfarm_types::Message::user("hi")]);
            let chunks: Vec<_> = client.stream(&mut request).await.unwrap().collect().await;
            chunks
                .into_iter()
                .map(|c| c.unwrap().choices[0].delta.content.clone().unwrap())
                .collect::<String>()
        })
    });
    for stream in futures_util::future::join_all(streams).await {
        assert_eq!(stream.unwrap(), "Hello");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(setup.store.recent(1000).await.unwrap().len(), 200);
}

#[tokio::test]
async fn redirects_point_at_the_base_url() {
    let setup = Setup::new("").await;
    let response = setup.chat(None, "mock/moved", false).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let message = json_body(response).await["error"]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        message.contains("301 Moved Permanently; check its base_url"),
        "{message}"
    );
}

#[tokio::test]
async fn content_filter_chunks_without_choices_pass_through() {
    let setup = Setup::new("").await;
    let body = text(setup.chat(None, "mock/azure", true).await).await;
    let events = events_of(&body);
    assert_eq!(
        events.len(),
        3,
        "the filter chunk and the content chunk, then [DONE]: {body}"
    );
    assert!(events[0].contains("prompt_filter_results"));
    assert!(!body.contains("usage"));
    let records = setup.records().await;
    assert_eq!(
        records[0].response_id.as_deref(),
        Some("chatcmpl-0"),
        "the empty ID of the filter chunk does not count"
    );
}
