//! The gateway between the consumer API and a mock provider, with a real journal.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use slopfarm_core::{Config, Gateway, Record, Source, Store};
use tower::ServiceExt;

/// What the mock provider received.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<(HeaderMap, Value)>>>);

impl Seen {
    fn last(&self) -> (HeaderMap, Value) {
        self.0
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("the provider got a request")
    }
}

fn sse(events: Vec<String>) -> Response {
    let body = events.into_iter().map(|e| format!("data: {e}\n\n")).collect::<String>() + "data: [DONE]\n\n";
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

/// A provider that answers every model, streaming or not.
fn provider(seen: Seen) -> Router {
    Router::new()
        .route(
            "/v1/chat/completions",
            post(move |headers: HeaderMap, body: axum::Json<Value>| async move {
                seen.0.lock().unwrap().push((headers, body.0.clone()));
                let model = body["model"].as_str().unwrap().to_owned();
                let usage = json!({"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10,
                                   "prompt_tokens_details": {"cached_tokens": 4}, "completion_tokens_details": {"reasoning_tokens": 1}});
                match model.as_str() {
                    "rejects-key" => return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": {"message": "bad key"}}))).into_response(),
                    "busy" => return (StatusCode::TOO_MANY_REQUESTS, axum::Json(json!({"error": {"message": "slow down"}}))).into_response(),
                    _ => {}
                }
                if body["stream"] == true {
                    let chunk = |content: &str| json!({"id": "1", "object": "chat.completion.chunk", "created": 1, "model": model,
                        "choices": [{"index": 0, "delta": {"content": content}}], "usage": null}).to_string();
                    let mut events = vec![chunk("Hel"), chunk("lo")];
                    if body["stream_options"]["include_usage"] == true {
                        events.push(json!({"id": "1", "object": "chat.completion.chunk", "created": 1, "model": model, "choices": [], "usage": usage}).to_string());
                    }
                    sse(events)
                } else {
                    axum::Json(json!({"id": "1", "object": "chat.completion", "created": 1, "model": model,
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "Hello"}, "finish_reason": "stop"}],
                        "usage": usage, "provider_specific": true}))
                    .into_response()
                }
            }),
        )
        .route(
            "/v1/models",
            get(|| async { axum::Json(json!({"object": "list", "data": [{"id": "big", "object": "model"}, {"id": "small", "object": "model"}]})) }),
        )
        .route(
            "/v1/completions",
            // Streams one chunk, then nothing until the consumer gives up.
            post(|| async {
                let first = futures_util::stream::iter([Ok::<_, std::convert::Infallible>(Bytes::from(
                    "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"text\":\"x\"}]}\n\n",
                ))]);
                let body = Body::from_stream(futures_util::StreamExt::chain(first, futures_util::stream::pending()));
                ([(header::CONTENT_TYPE, "text/event-stream")], body)
            }),
        )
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
        "slopfarm-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Setup {
    api: Router,
    store: Store,
    writer: tokio::task::JoinHandle<()>,
    seen: Seen,
}

impl Setup {
    async fn new(extra_config: &str) -> Self {
        let seen = Seen::default();
        let base = serve(provider(seen.clone())).await;
        let dir = temp_dir();
        std::fs::write(dir.join("upstream.key"), "upstream-secret\n").unwrap();
        std::fs::write(dir.join("alice.key"), "alice-key").unwrap();
        let config = format!(
            "[providers.mock]\nbase_url = \"{base}\"\napi_key_file = \"{dir}/upstream.key\"\nheaders = {{ \"X-Title\" = \"slopfarm\" }}\n\
             [aliases]\nfast = \"mock/small\"\n{extra_config}",
            dir = dir.display(),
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
            seen,
        }
    }

    async fn call(&self, path: &str, key: Option<&str>, body: Value) -> Response {
        let mut request = Request::post(path).header(header::CONTENT_TYPE, "application/json");
        if let Some(key) = key {
            request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        self.api
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }

    /// Stops the gateway and returns the journal, oldest record first.
    async fn records(self) -> Vec<Record> {
        drop(self.api);
        self.writer.await.unwrap();
        let mut records = self.store.recent(100).await.unwrap();
        records.reverse();
        records
    }
}

async fn text(response: Response) -> String {
    String::from_utf8(response.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

fn chat(model: &str) -> Value {
    json!({"model": model, "messages": [{"role": "user", "content": "hi"}], "top_k": 5})
}

#[tokio::test]
async fn passes_requests_and_answers_through() {
    let setup = Setup::new("").await;
    let response = setup.call("/v1/chat/completions", None, chat("mock/big")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "Hello");
    assert_eq!(body["provider_specific"], true);

    let (headers, request) = setup.seen.last();
    assert_eq!(headers[header::AUTHORIZATION], "Bearer upstream-secret");
    assert_eq!(headers["x-title"], "slopfarm");
    assert_eq!(
        request,
        json!({"model": "big", "messages": [{"role": "user", "content": "hi"}], "top_k": 5})
    );

    let response = setup.call("/v1/chat/completions", None, chat("fast")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(setup.seen.last().1["model"], "small");

    let records = setup.records().await;
    assert_eq!(records.len(), 2);
    let r = &records[0];
    assert_eq!(
        (r.model.as_str(), &*r.provider, r.upstream_model.as_str()),
        ("mock/big", "mock", "big")
    );
    assert_eq!((r.status, r.stream, r.client.clone()), (200, false, None));
    assert_eq!(
        (
            r.prompt_tokens,
            r.completion_tokens,
            r.cached_tokens,
            r.reasoning_tokens
        ),
        (Some(7), Some(3), Some(4), Some(1))
    );
    assert_eq!(r.endpoint, "/chat/completions");
    assert_eq!(records[1].model, "fast");
}

#[tokio::test]
async fn streams_hide_usage_unless_asked() {
    let setup = Setup::new("").await;
    let mut request = chat("mock/big");
    request["stream"] = json!(true);
    let body = text(setup.call("/v1/chat/completions", None, request.clone()).await).await;
    assert_eq!(
        setup.seen.last().1["stream_options"]["include_usage"],
        true,
        "the gateway always asks for usage"
    );
    assert!(!body.contains("usage"), "{body}");
    assert_eq!(body.matches("data: ").count(), 3, "{body}");
    assert!(body.ends_with("data: [DONE]\n\n"));

    request["stream_options"] = json!({"include_usage": true});
    let body = text(setup.call("/v1/chat/completions", None, request).await).await;
    assert!(body.contains("\"prompt_tokens\":7"), "{body}");

    let records = setup.records().await;
    for r in &records {
        assert_eq!((r.status, r.stream, r.completion_tokens), (200, true, Some(3)));
        assert!(r.ttft.is_some() && r.ttft <= Some(r.duration));
    }
}

#[tokio::test]
async fn unknown_models_are_not_found() {
    let setup = Setup::new("").await;
    for model in ["gpt-5", "nope/gpt-5"] {
        let response = setup.call("/v1/chat/completions", None, chat(model)).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body: Value = serde_json::from_str(&text(response).await).unwrap();
        assert_eq!(body["error"]["code"], "model_not_found");
    }
}

#[tokio::test]
async fn clients_need_their_keys() {
    let setup = Setup::new("[clients.alice]\nkey_file = \"$DIR/alice.key\"").await;
    for key in [None, Some("wrong")] {
        let response = setup.call("/v1/chat/completions", key, chat("mock/big")).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let response = setup
        .call("/v1/chat/completions", Some("alice-key"), chat("mock/big"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let records = setup.records().await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].client.as_deref(), Some("alice"));
}

#[tokio::test]
async fn provider_errors() {
    let setup = Setup::new("[providers.down]\nbase_url = \"http://127.0.0.1:9/v1\"").await;

    let response = setup.call("/v1/chat/completions", None, chat("mock/busy")).await;
    assert_eq!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "rate limits pass through"
    );

    let response = setup.call("/v1/chat/completions", None, chat("mock/rejects-key")).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "the consumer's key is fine");
    assert!(
        text(response)
            .await
            .contains("the provider rejected the gateway: bad key")
    );

    let response = setup.call("/v1/chat/completions", None, chat("down/x")).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = text(response).await;
    assert!(body.contains("cannot reach the upstream endpoint"), "{body}");

    let statuses: Vec<_> = setup.records().await.iter().map(|r| r.status).collect();
    assert_eq!(statuses, [429, 502, 502]);
}

#[tokio::test]
async fn models_of_all_providers() {
    let setup = Setup::new("[providers.down]\nbase_url = \"http://127.0.0.1:9/v1\"").await;
    let request = Request::get("/v1/models").body(Body::empty()).unwrap();
    let body: Value = serde_json::from_str(&text(setup.api.clone().oneshot(request).await.unwrap()).await).unwrap();
    let ids: Vec<_> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["fast", "mock/big", "mock/small"]);
}

#[tokio::test]
async fn consumers_that_leave_are_recorded() {
    let setup = Setup::new("").await;
    let request = json!({"model": "mock/coder", "prompt": "fn", "stream": true});
    let mut body = setup.call("/v1/completions", None, request).await.into_body();
    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert!(first.starts_with(b"data: {"));
    drop(body);

    let records = setup.records().await;
    assert_eq!(records[0].status, 499);
    assert_eq!(records[0].endpoint, "/completions");
    assert!(records[0].ttft.is_some());
}

#[test]
fn configuration_errors() {
    let invalid = |config: &str| {
        let config = Config::parse(config, Source::Builtin).unwrap();
        let store = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(Store::open(&temp_dir().join("db")))
            .unwrap();
        let (journal, _writer) = store.journal(None).unwrap();
        Gateway::new(&config, journal, store).unwrap_err().to_string()
    };
    assert!(invalid("[providers.x]\nbase_url = \"nope\"").contains("provider x"));
    assert!(
        invalid("[providers.x]\nbase_url = \"http://x\"\napi_key_file = \"/nonexistent\"").contains("/nonexistent")
    );
    assert!(invalid("[aliases]\na = \"nope/x\"").contains("alias a"));
    assert!(invalid("[providers.\"a/b\"]\nbase_url = \"http://x\"").contains("contains '/'"));
}

/// Over real TCP: the provider sends each chunk only after the consumer received the
/// previous one, so any buffering between them would stall the stream.
#[tokio::test(flavor = "multi_thread")]
async fn streams_pass_without_buffering_over_tcp() {
    use futures_util::StreamExt;
    use slopfarm_types::{ChatRequest, Message};
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc;

    let (send, received) = mpsc::channel::<String>(1);
    let received = Arc::new(Mutex::new(Some(received)));
    let provider = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let received = received.lock().unwrap().take().unwrap();
            let events = futures_util::stream::unfold(received, |mut rx| async move {
                rx.recv()
                    .await
                    .map(|e| (Ok::<_, std::convert::Infallible>(Bytes::from(e)), rx))
            });
            async move { ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(events)) }
        }),
    );
    let base = serve(provider).await;
    let config = Config::parse(&format!("[providers.mock]\nbase_url = \"{base}\""), Source::Builtin).unwrap();
    let store = Store::open(&temp_dir().join("journal.db")).await.unwrap();
    let (journal, writer) = store.journal(None).unwrap();
    tokio::spawn(writer);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = format!("http://{}/v1", listener.local_addr().unwrap());
    let api = slopfarm_downstream::router(Gateway::new(&config, journal, store).unwrap());
    tokio::spawn(slopfarm_downstream::serve(listener, api, std::future::pending()));

    let client = slopfarm_upstream::Client::new(&gateway).unwrap();
    let mut chunks = client
        .stream(&mut ChatRequest::new("mock/m", vec![Message::user("hi")]))
        .await
        .unwrap();
    let mut slowest = Duration::ZERO;
    for i in 0..200 {
        let sent = Instant::now();
        let chunk = json!({"id": "1", "choices": [{"index": 0, "delta": {"content": i.to_string()}}]});
        send.send(format!("data: {chunk}\n\n")).await.unwrap();
        let chunk = tokio::time::timeout(Duration::from_secs(5), chunks.next())
            .await
            .expect("no buffering")
            .unwrap()
            .unwrap();
        assert_eq!(chunk.choices[0].delta.content, Some(i.to_string()));
        slowest = slowest.max(sent.elapsed());
    }
    send.send("data: [DONE]\n\n".into()).await.unwrap();
    assert!(chunks.next().await.is_none());
    println!("slowest chunk through the gateway: {slowest:?}");
    // Nagle's algorithm and delayed ACKs would add tens of milliseconds.
    assert!(slowest < Duration::from_millis(20), "{slowest:?}");
}
