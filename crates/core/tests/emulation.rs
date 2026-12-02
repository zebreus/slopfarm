//! Providers that lack features, behind the gateway. The mock provider rejects every
//! request that uses a feature it lacks, so a passing test shows both that the gateway
//! never sent the feature and that the consumer still got it.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use slopfarm_core::{Config, Gateway, Record, Source, Store};
use tower::ServiceExt;

/// A provider that lacks the features named in `lacks` and rejects requests using them.
#[derive(Clone, Default)]
struct Limited {
    lacks: Vec<&'static str>,
    seen: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
}

fn rejection(feature: &str) -> Response {
    let error = json!({"error": {"message": format!("unsupported: {feature}"), "type": "invalid_request_error"}});
    (StatusCode::BAD_REQUEST, axum::Json(error)).into_response()
}

fn sse(events: Vec<Value>) -> Response {
    let body = events.iter().map(|e| format!("data: {e}\n\n")).collect::<String>() + "data: [DONE]\n\n";
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn chunk(delta: Value) -> Value {
    json!({"id": "up", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": delta}]})
}

impl Limited {
    fn used(body: &Value) -> Vec<&'static str> {
        let mut used = Vec::new();
        let messages = body["messages"].as_array().cloned().unwrap_or_default();
        let checks: [(&str, bool); 12] = [
            ("streaming", body["stream"] == true),
            ("whole_answers", body["stream"] != true),
            ("multiple_choices", body["n"].as_u64().is_some_and(|n| n > 1)),
            ("stop", body.get("stop").is_some()),
            ("seed", body.get("seed").is_some()),
            ("reasoning_effort", body.get("reasoning_effort").is_some()),
            ("logprobs", body.get("logprobs").is_some()),
            (
                "functions",
                body.get("functions").is_some() || body.get("function_call").is_some(),
            ),
            ("parallel_tool_calls", body.get("parallel_tool_calls").is_some()),
            ("developer_role", messages.iter().any(|m| m["role"] == "developer")),
            ("content_parts", messages.iter().any(|m| m["content"].is_array())),
            ("max_completion_tokens", body.get("max_completion_tokens").is_some()),
        ];
        used.extend(checks.into_iter().filter(|(_, on)| *on).map(|(name, _)| name));
        if body["response_format"]["type"] == "json_object" {
            used.push("json_object");
        }
        if body["stream_options"]["include_usage"] == true {
            used.push("stream_usage");
        }
        used
    }

    async fn chat(self, headers: HeaderMap, body: Value) -> Response {
        self.seen.lock().unwrap().push((headers, body.clone()));
        if let Some(feature) = Self::used(&body).into_iter().find(|f| self.lacks.contains(f)) {
            return rejection(feature);
        }
        let usage = json!({"prompt_tokens": 5, "completion_tokens": 7, "total_tokens": 12});
        let tools = body["model"] == "tools";
        if body["stream"] == true {
            let mut events = if tools {
                vec![
                    chunk(
                        json!({"role": "assistant", "tool_calls": [{"index": 0, "id": "a", "type": "function", "function": {"name": "f", "arguments": "{\"x\":"}}]}),
                    ),
                    chunk(json!({"tool_calls": [{"index": 0, "function": {"arguments": "1}"}}]})),
                    chunk(
                        json!({"tool_calls": [{"index": 1, "id": "b", "type": "function", "function": {"name": "g", "arguments": "{}"}}]}),
                    ),
                ]
            } else {
                ["Hel", "lo E", "ND wo", "rld"]
                    .iter()
                    .map(|piece| chunk(json!({"content": piece})))
                    .collect()
            };
            let mut last = chunk(json!({}));
            last["choices"][0]["finish_reason"] = json!(if tools { "tool_calls" } else { "stop" });
            if body["model"] == "usage-on-last" {
                // Some providers attach usage to the last content chunk.
                last["usage"] = usage.clone();
            }
            events.push(last);
            if body["stream_options"]["include_usage"] == true && body["model"] != "usage-on-last" {
                events.push(json!({"id": "up", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [], "usage": usage}));
            }
            return sse(events);
        }
        let message = if tools {
            json!({"role": "assistant", "content": null, "tool_calls": [
                {"id": "a", "type": "function", "function": {"name": "f", "arguments": "{\"x\":1}"}},
                {"id": "b", "type": "function", "function": {"name": "g", "arguments": "{}"}}]})
        } else {
            json!({"role": "assistant", "content": "Hello END world"})
        };
        let finish = if tools { "tool_calls" } else { "stop" };
        axum::Json(
            json!({"id": "up", "object": "chat.completion", "created": 1, "model": "m", "usage": usage,
                          "choices": [{"index": 0, "finish_reason": finish, "message": message}]}),
        )
        .into_response()
    }
}

async fn serve(provider: Limited) -> String {
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |h: HeaderMap, b: axum::Json<Value>| provider.clone().chat(h, b.0)),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}/v1")
}

fn temp_dir() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "slopfarm-emulation-{}-{}",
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
    limited: Limited,
}

impl Setup {
    /// A gateway in front of a provider `limited` that lacks `lacks`, declared in the
    /// configuration with `provider` (TOML lines for the provider), and a provider
    /// `full` that has everything.
    async fn new(lacks: &[&'static str], provider: &str, extra: &str) -> Self {
        let limited = Limited {
            lacks: lacks.to_vec(),
            ..Limited::default()
        };
        let limited_base = serve(limited.clone()).await;
        let full_base = serve(Limited::default()).await;
        let dir = temp_dir();
        std::fs::write(dir.join("key"), "secret").unwrap();
        let declared = lacks.iter().map(|f| format!("\"{f}\"")).collect::<Vec<_>>().join(", ");
        let config = format!(
            "[providers.limited]\nbase_url = \"{limited_base}\"\napi_key_file = \"{key}\"\nlacks = [{declared}]\n{provider}\n\
             [providers.full]\nbase_url = \"{full_base}\"\n{extra}",
            key = dir.join("key").display(),
        );
        let config = Config::parse(&config, Source::Builtin).unwrap();
        let store = Store::open(&dir.join("journal.db")).await.unwrap();
        let (journal, writer) = store.journal(None).unwrap();
        let gateway = Gateway::new(&config, journal, store.clone()).unwrap();
        Self {
            api: slopfarm_downstream::router(gateway),
            store,
            writer: tokio::spawn(writer),
            limited,
        }
    }

    async fn chat(&self, body: Value) -> Response {
        let request = Request::post("/v1/chat/completions")
            .body(Body::from(body.to_string()))
            .unwrap();
        self.api.clone().oneshot(request).await.unwrap()
    }

    /// What the limited provider received last.
    fn sent(&self) -> (HeaderMap, Value) {
        self.limited
            .seen
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("the provider got a request")
    }

    async fn records(self) -> Vec<Record> {
        drop(self.api);
        self.writer.await.unwrap();
        let mut records = self.store.recent(100).await.unwrap();
        records.reverse();
        records
    }
}

fn request(model: &str, extra: Value) -> Value {
    let mut body = json!({"model": format!("limited/{model}"), "messages": [{"role": "user", "content": "hi"}]});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    body
}

async fn json_of(response: Response) -> Value {
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

/// The JSON of each event of a stream, without `[DONE]`.
async fn events(response: Response) -> Vec<Value> {
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.ends_with("data: [DONE]\n\n"), "{body}");
    body.split_terminator("\n\n")
        .filter_map(|e| e.strip_prefix("data: "))
        .filter(|e| *e != "[DONE]")
        .map(|e| serde_json::from_str(e).unwrap())
        .collect()
}

fn streamed_text(events: &[Value], index: u64) -> String {
    events
        .iter()
        .flat_map(|e| e["choices"].as_array().cloned().unwrap_or_default())
        .filter(|c| c["index"] == index)
        .filter_map(|c| c["delta"]["content"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn streams_from_a_provider_without_streaming() {
    let setup = Setup::new(&["streaming"], "", "").await;
    let events = events(setup.chat(request("say", json!({"stream": true}))).await).await;
    assert_eq!(streamed_text(&events, 0), "Hello END world");
    assert_eq!(events.last().unwrap()["choices"][0]["finish_reason"], "stop");
    assert!(setup.sent().1.get("stream").is_none());
}

#[tokio::test]
async fn whole_answers_from_a_provider_that_only_streams() {
    let setup = Setup::new(&["whole_answers"], "", "").await;
    let answer = json_of(setup.chat(request("say", json!({}))).await).await;
    assert_eq!(answer["object"], "chat.completion");
    assert_eq!(answer["choices"][0]["message"]["content"], "Hello END world");
    assert_eq!(answer["choices"][0]["finish_reason"], "stop");
    assert_eq!(answer["usage"]["total_tokens"], 12, "the gateway asked for usage");

    let answer = json_of(setup.chat(request("tools", json!({}))).await).await;
    let calls = &answer["choices"][0]["message"]["tool_calls"];
    assert_eq!(
        calls[0]["function"]["arguments"], "{\"x\":1}",
        "pieces of arguments assembled"
    );
    assert_eq!(calls[1]["id"], "b");
    assert_eq!(answer["choices"][0]["finish_reason"], "tool_calls");
}

#[tokio::test]
async fn several_choices_from_a_provider_with_one() {
    let setup = Setup::new(&["multiple_choices"], "", "").await;
    let answer = json_of(setup.chat(request("say", json!({"n": 3}))).await).await;
    let indices: Vec<_> = answer["choices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["index"].as_u64().unwrap())
        .collect();
    assert_eq!(indices, [0, 1, 2]);
    assert_eq!(answer["usage"]["total_tokens"], 36, "the usage of all copies");

    let events = events(
        setup
            .chat(request(
                "say",
                json!({"n": 3, "stream": true, "stream_options": {"include_usage": true}}),
            ))
            .await,
    )
    .await;
    for index in 0..3 {
        assert_eq!(streamed_text(&events, index), "Hello END world", "choice {index}");
    }
    assert!(
        events.iter().all(|e| e["id"] == events[0]["id"]),
        "one ID for the whole answer"
    );
    let usage: Vec<_> = events.iter().filter(|e| !e["usage"].is_null()).collect();
    assert_eq!(usage.len(), 1, "one usage chunk at the end");
    assert_eq!(usage[0]["usage"]["completion_tokens"], 21);
    assert_eq!(events.last().unwrap()["choices"], json!([]));
}

#[tokio::test]
async fn stop_sequences_from_a_provider_without_them() {
    let setup = Setup::new(&["stop"], "", "").await;
    let answer = json_of(setup.chat(request("say", json!({"stop": ["END"]}))).await).await;
    assert_eq!(answer["choices"][0]["message"]["content"], "Hello ");
    assert_eq!(answer["choices"][0]["finish_reason"], "stop");

    // "END" arrives split across chunks: "lo E" and "ND wo".
    let events = events(setup.chat(request("say", json!({"stop": "END", "stream": true}))).await).await;
    assert_eq!(streamed_text(&events, 0), "Hello ");
    let finishes: Vec<_> = events
        .iter()
        .filter_map(|e| e["choices"][0]["finish_reason"].as_str())
        .collect();
    assert_eq!(finishes, ["stop"]);
    assert!(setup.sent().1.get("stop").is_none());
}

#[tokio::test]
async fn deprecated_functions_through_tools() {
    let setup = Setup::new(&["functions"], "", "").await;
    let body = json!({"functions": [{"name": "f", "parameters": {"type": "object"}}], "function_call": "auto"});
    let answer = json_of(setup.chat(request("tools", body.clone())).await).await;
    let choice = &answer["choices"][0];
    assert_eq!(choice["message"]["function_call"]["name"], "f");
    assert!(choice["message"].get("tool_calls").is_none());
    assert_eq!(choice["finish_reason"], "function_call");
    assert_eq!(setup.sent().1["tools"][0]["function"]["name"], "f");

    let mut stream = body;
    stream["stream"] = json!(true);
    let events = events(setup.chat(request("tools", stream)).await).await;
    let arguments: String = events
        .iter()
        .filter_map(|e| e["choices"][0]["delta"]["function_call"]["arguments"].as_str())
        .collect();
    assert_eq!(arguments, "{\"x\":1}", "only the first call, as a function call");
    assert!(
        events
            .iter()
            .all(|e| e["choices"][0]["delta"].get("tool_calls").is_none())
    );
}

#[tokio::test]
async fn one_tool_call_from_a_provider_without_the_switch() {
    let setup = Setup::new(&["parallel_tool_calls"], "", "").await;
    let answer = json_of(
        setup
            .chat(request("tools", json!({"parallel_tool_calls": false})))
            .await,
    )
    .await;
    assert_eq!(
        answer["choices"][0]["message"]["tool_calls"].as_array().unwrap().len(),
        1
    );
    let events = events(
        setup
            .chat(request("tools", json!({"parallel_tool_calls": false, "stream": true})))
            .await,
    )
    .await;
    let ids: Vec<_> = events
        .iter()
        .filter_map(|e| e["choices"][0]["delta"]["tool_calls"][0]["id"].as_str())
        .collect();
    assert_eq!(ids, ["a"]);
}

#[tokio::test]
async fn lossless_rewrites() {
    let setup = Setup::new(
        &[
            "developer_role",
            "content_parts",
            "max_completion_tokens",
            "json_object",
        ],
        "",
        "",
    )
    .await;
    let body = json!({
        "max_completion_tokens": 64, "response_format": {"type": "json_object"},
        "messages": [{"role": "developer", "content": [{"type": "text", "text": "be "}, {"type": "text", "text": "brief"}]},
                     {"role": "user", "content": "hi"}]
    });
    json_of(setup.chat(request("say", body)).await).await;
    let sent = setup.sent().1;
    assert_eq!(sent["messages"][0], json!({"role": "system", "content": "be brief"}));
    assert_eq!(sent["max_tokens"], 64);
    assert_eq!(
        sent["response_format"]["json_schema"]["schema"],
        json!({"type": "object"})
    );
}

#[tokio::test]
async fn hints_are_left_out_and_reported() {
    let setup = Setup::new(&["seed", "reasoning_effort"], "", "").await;
    let response = setup
        .chat(request("say", json!({"seed": 3, "reasoning_effort": "high"})))
        .await;
    assert_eq!(response.headers()["slopfarm-ignored"], "seed, reasoning_effort");
    json_of(response).await;
    let sent = setup.sent().1;
    assert!(sent.get("seed").is_none() && sent.get("reasoning_effort").is_none());
}

#[tokio::test]
async fn what_cannot_be_emulated_is_refused_or_routed_elsewhere() {
    let setup = Setup::new(
        &["logprobs"],
        "",
        "[aliases]\nprecise = [\"limited/say\", \"full/say\"]",
    )
    .await;
    let response = setup.chat(request("say", json!({"logprobs": true}))).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["error"]["code"], "unsupported_feature");
    assert_eq!(body["error"]["param"], "logprobs");
    assert!(setup.limited.seen.lock().unwrap().is_empty(), "nothing was sent");

    let body = json!({"model": "precise", "logprobs": true, "messages": [{"role": "user", "content": "hi"}]});
    let answer = json_of(setup.chat(body).await).await;
    assert_eq!(answer["choices"][0]["message"]["content"], "Hello END world");
    let records = setup.records().await;
    assert_eq!((records[1].attempts, &*records[1].provider), (2, "full"));
}

#[tokio::test]
async fn usage_attached_to_the_last_content_chunk_moves_to_its_own() {
    let setup = Setup::new(&[], "", "").await;
    let events = events(
        setup
            .chat(request(
                "usage-on-last",
                json!({"stream": true, "stream_options": {"include_usage": true}}),
            ))
            .await,
    )
    .await;
    let last = events.last().unwrap();
    assert_eq!(last["choices"], json!([]));
    assert_eq!(last["usage"]["total_tokens"], 12);
    assert!(events[..events.len() - 1].iter().all(|e| e["usage"].is_null()));
}

#[tokio::test]
async fn dialects_spell_requests_their_way() {
    let setup = Setup::new(&[], "dialect = \"mistral\"", "").await;
    let body = json!({"seed": 9, "tool_choice": "required", "tools": [{"type": "function", "function": {"name": "f"}}],
        "messages": [{"role": "user", "content": "hi"},
                     {"role": "assistant", "content": null, "tool_calls": [{"id": "call_0123456789abcdef", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
                     {"role": "tool", "tool_call_id": "call_0123456789abcdef", "content": "ok"}]});
    json_of(setup.chat(request("say", body)).await).await;
    let sent = setup.sent().1;
    assert_eq!(sent["random_seed"], 9);
    assert_eq!(sent["tool_choice"], "required", "Mistral documents `required`");
    let id = sent["messages"][1]["tool_calls"][0]["id"].as_str().unwrap();
    assert_eq!(id.len(), 9);
    assert_eq!(sent["messages"][2]["tool_call_id"], id);

    let setup = Setup::new(&[], "dialect = \"azure\"", "").await;
    json_of(setup.chat(request("say", json!({"max_tokens": 10}))).await).await;
    let (headers, sent) = setup.sent();
    assert_eq!(headers["api-key"], "secret");
    assert!(headers.get(header::AUTHORIZATION).is_none());
    assert_eq!(
        sent["max_completion_tokens"], 10,
        "OpenAI's reasoning models reject max_tokens"
    );
}

#[tokio::test]
async fn secret_headers_come_from_files() {
    let dir = temp_dir();
    std::fs::write(dir.join("gateway-token"), "cf-secret\n").unwrap();
    let provider = format!(
        "secret_headers = {{ \"cf-aig-authorization\" = \"{}\" }}",
        dir.join("gateway-token").display()
    );
    let setup = Setup::new(&[], &provider, "").await;
    json_of(setup.chat(request("say", json!({}))).await).await;
    let (headers, _) = setup.sent();
    assert_eq!(headers["cf-aig-authorization"], "cf-secret");
    assert_eq!(
        headers[header::AUTHORIZATION],
        "Bearer secret",
        "next to the provider key"
    );
}

/// A server with an image at `/a.png`, a redirect to it at `/moved`, and a page at `/page`.
async fn serve_images() -> String {
    use axum::routing::get;
    let router = Router::new()
        .route(
            "/a.png",
            get(|| async { ([(header::CONTENT_TYPE, "image/png")], &b"\x89PNG fake"[..]) }),
        )
        .route(
            "/moved",
            get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/a.png")]) }),
        )
        .route(
            "/page",
            get(|| async { ([(header::CONTENT_TYPE, "text/html")], "<html>") }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn image_urls_are_fetched_for_a_provider_that_takes_images_inline() {
    let images = serve_images().await;
    let setup = Setup::new(&["remote_images"], "", "").await;
    let with_image = |url: String| {
        let content =
            json!([{"type": "text", "text": "what is this?"}, {"type": "image_url", "image_url": {"url": url}}]);
        request("say", json!({"messages": [{"role": "user", "content": content}]}))
    };
    json_of(setup.chat(with_image(format!("{images}/moved"))).await).await;
    let (_, sent) = setup.sent();
    assert_eq!(
        sent["messages"][0]["content"][1]["image_url"]["url"], "data:image/png;base64,iVBORyBmYWtl",
        "the image behind the redirect, inline"
    );

    for path in ["/page", "/missing.png"] {
        let response = setup.chat(with_image(format!("{images}{path}"))).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error: Value = serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(error["error"]["code"], "invalid_image_url", "{error}");
    }
}
