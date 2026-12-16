//! What the end-to-end tests share: mock providers on real ports, a gateway with a real
//! journal, and readers of what it answers. Each test binary uses part of it.
#![allow(dead_code)]

use std::fmt::{Debug, Display, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use slopfarm_core::{Attempt, Config, FetchedPrices, Gateway, Limits, Recommender, Record, SignIns, Source, Store};
use tower::ServiceExt;

/// Serves a mock provider on a free port; its base URL.
pub async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}/v1")
}

/// A stream of server-sent events with these data, ending with `[DONE]`.
pub fn sse(events: impl IntoIterator<Item = impl Display>) -> Response {
    let mut body = String::new();
    for event in events {
        let _ = write!(body, "data: {event}\n\n");
    }
    ([(header::CONTENT_TYPE, "text/event-stream")], body + "data: [DONE]\n\n").into_response()
}

/// OpenCode Go with its `models` and its `usage`, where given, that answers with `chat`:
/// its base URL.
pub async fn go<H: axum::handler::Handler<T, ()>, T: 'static>(
    models: Option<Value>,
    usage: Option<Value>,
    chat: H,
) -> String {
    use axum::routing::{get, post};
    let mut router = Router::new().route("/inference/go/openai/v1/chat/completions", post(chat));
    if let Some(models) = models {
        router = router.route(
            "/inference/go/openai/v1/models",
            get(move || async move { axum::Json(models) }),
        );
    }
    if let Some(usage) = usage {
        router = router.route("/inference/go/v1/usage", get(move || async move { axum::Json(usage) }));
    }
    let served = serve(router).await;
    format!("{}/inference/go/openai/v1", served.trim_end_matches("/v1"))
}

/// A provider's whole answer: `content` from `model`, and its `usage`, if not null.
pub fn completion(model: impl serde::Serialize, content: &str, usage: Value) -> Response {
    let answer = json!({"id": "up", "object": "chat.completion", "created": 1, "model": model, "usage": usage,
        "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": content}}]});
    axum::Json(answer).into_response()
}

/// A stream of server-sent events that begins with `first` and goes on as `then` does: with
/// an error, say, or with nothing ever.
pub fn stream_of(
    first: Value,
    then: impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send + 'static,
) -> Response {
    let first = futures_util::stream::iter([Ok(Bytes::from(format!("data: {first}\n\n")))]);
    let body = Body::from_stream(futures_util::StreamExt::chain(first, then));
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

/// A chunk of a provider's stream: `choices` from `model`.
pub fn chunk(model: impl serde::Serialize, choices: Value) -> Value {
    json!({"id": "up", "object": "chat.completion.chunk", "created": 1, "model": model, "choices": choices})
}

/// A chunk of a provider's stream with one choice: `delta` from `m`.
pub fn delta(delta: Value) -> Value {
    chunk("m", json!([{"index": 0, "delta": delta}]))
}

/// A provider's answer to a request, streamed if it asks for that: `content`, and its
/// `usage` last.
pub fn answer(body: &Value, content: &str, usage: Value) -> Response {
    let model = &body["model"];
    if body["stream"] == true {
        let choices =
            json!([{"index": 0, "delta": {"role": "assistant", "content": content}, "finish_reason": "stop"}]);
        let mut last = chunk(model, json!([]));
        last["usage"] = usage;
        return sse([chunk(model, choices), last]);
    }
    completion(model, content, usage)
}

/// Secrets of four kinds, built from pieces so that scanners do not take them for real:
/// the last of a provider that no kind names.
pub fn secrets() -> [String; 4] {
    [
        format!("{}{}", "AK", "IAQ3ZRV7T2N8LMXWCB"),
        format!("{}{}", "gh", "p_Zq8XkL2mN4pR6sT8vW0yA1bC3dE5fG7hJ9kM"),
        format!("{}{}", "sk-ant-", "api03-") + &"Ab3_Cd5-Ef7Gh9Ij1Kl3Mn5Op7Qr9St1Uv3Wx5Yz7".repeat(2) + "AA",
        format!("{}{}", "ow", "m_9ddjgs3fse747mq384908krdxqx293rr8frenvrt98rxm"),
    ]
}

/// What a mock provider received: the headers and body of each request.
#[derive(Clone, Default)]
pub struct Seen(pub Arc<Mutex<Vec<(HeaderMap, Value)>>>);

impl Seen {
    pub fn push(&self, headers: HeaderMap, body: Value) {
        self.0.lock().unwrap().push((headers, body));
    }

    /// The request it received last.
    pub fn last(&self) -> (HeaderMap, Value) {
        self.0
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("the provider got a request")
    }
}

/// Serves an image at `/a.png`, one of 17 MiB at `/large.png`, a relative redirect to
/// the first at `/old/moved` and a web page at `/page`: the base URL.
pub async fn serve_images() -> String {
    use axum::routing::get;
    let router = Router::new()
        .route(
            "/a.png",
            get(|| async { ([(header::CONTENT_TYPE, "image/png")], &b"\x89PNG fake"[..]) }),
        )
        .route(
            "/old/moved",
            get(|| async { (StatusCode::FOUND, [(header::LOCATION, "../a.png")]) }),
        )
        .route(
            "/page",
            get(|| async { ([(header::CONTENT_TYPE, "text/html")], "<html>") }),
        )
        .route(
            "/large.png",
            get(|| async { ([(header::CONTENT_TYPE, "image/png")], vec![0; 17 << 20]) }),
        );
    serve(router).await.strip_suffix("/v1").unwrap().to_owned()
}

/// Artificial Analysis for a free key, which the Pro list refuses, with these benchmarks:
/// a new directory with the key in `aa.key`, and the configuration that names both.
pub async fn artificial_analysis(models: Value) -> (PathBuf, String) {
    use axum::routing::get;
    let pro = || async { (StatusCode::FORBIDDEN, axum::Json(json!({"error": "Pro only"}))) };
    let free = move || async move {
        axum::Json(json!({"tier": "free", "intelligence_index_version": 5,
            "pagination": {"page": 1, "page_size": 200, "total_pages": 1, "has_more": false}, "data": models}))
    };
    let router = Router::new()
        .route("/api/v2/language/models", get(pro))
        .route("/api/v2/language/models/free", get(free));
    let base = serve(router).await;
    let dir = temp_dir();
    std::fs::write(dir.join("aa.key"), "aa-key\n").unwrap();
    let config = format!(
        "[artificial_analysis]\napi_key_file = \"$DIR/aa.key\"\nbase_url = \"{}/api/v2\"\n",
        base.trim_end_matches("/v1")
    );
    (dir, config)
}

/// A benchmark: Artificial Analysis's name and slug, the index, the cost of a task and
/// the input and output prices it assumes.
pub fn benchmark(name: &str, slug: &str, intelligence: f64, cost: f64, price: (f64, f64)) -> Value {
    json!({"id": slug, "name": name, "slug": slug, "model_creator": {"id": "lab", "name": "Lab"},
        "evaluations": {"artificial_analysis_intelligence_index": intelligence},
        "artificial_analysis_intelligence_index_cost": {"cost_per_task": {"total_cost": cost}},
        "pricing": {"price_1m_input_tokens": price.0, "price_1m_output_tokens": price.1}})
}

/// A MiniMax plan a day into its week that answers after 300 ms with a million tokens in
/// and 100,000 out, each answer of MiniMax-M4 taking 6 points of the week, half again what
/// its share of the plan expects, and that limits MiniMax-M3.1-Flash. Like MiniMax, it
/// books an answer's points after it answered: 400 ms after. The 5 hours and the week used,
/// in points, are in `used`.
pub fn minimax(used: Arc<Mutex<(u32, u32)>>) -> Router {
    let now = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH))
        .unwrap()
        .as_millis() as u64;
    let (hour, day) = (3_600_000, 86_400_000);
    let points = used.clone();
    let remains = move || {
        let (five_hours, week) = *points.lock().unwrap();
        async move {
            axum::Json(json!({"model_remains": [{
                "model_name": "general", "start_time": now - hour, "end_time": now + 4 * hour,
                "current_interval_status": 1, "current_interval_remaining_percent": 100 - five_hours,
                "weekly_start_time": now - day, "weekly_end_time": now + 6 * day,
                "current_weekly_status": 1, "current_weekly_remaining_percent": 100 - week
            }], "base_resp": {"status_code": 0, "status_msg": "success"}}))
        }
    };
    let answer = move |axum::Json(body): axum::Json<Value>| {
        let used = used.clone();
        async move {
            if body["model"] == "MiniMax-M3.1-Flash" {
                return (StatusCode::TOO_MANY_REQUESTS, "rate limited").into_response();
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                used.lock().unwrap().1 += 6;
            });
            let usage = json!({"prompt_tokens": 1_000_000, "completion_tokens": 100_000, "total_tokens": 1_100_000});
            completion(&body["model"], "ok", usage)
        }
    };
    let search = || async {
        axum::Json(
            json!({"organic": [{"title": "News", "link": "https://news.example/", "snippet": "None",
            "date": ""}], "base_resp": {"status_code": 0, "status_msg": "success"}}),
        )
    };
    use axum::routing::{get, post};
    Router::new()
        .route("/v1/token_plan/remains", get(remains))
        .route("/v1/chat/completions", post(answer))
        .route("/v1/coding_plan/search", post(search))
}

/// Makes the model lists that the database in `dir` keeps an hour old, so that they are
/// due to be fetched again.
pub async fn age_model_lists(dir: &Path) {
    let hour_ago = SystemTime::now() - Duration::from_secs(3600);
    let millis = hour_ago.duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
    let db = turso::Builder::new_local(dir.join("journal.db").to_str().unwrap())
        .build()
        .await
        .unwrap();
    (db.connect().unwrap())
        .execute("UPDATE model_lists SET fetched = ?1", (millis,))
        .await
        .unwrap();
}

/// A new, empty directory.
pub fn temp_dir() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "slopfarm-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Why a gateway with the configuration does not start.
pub async fn start_error(config: &str) -> String {
    let config = Config::parse(config, Source::Builtin).unwrap();
    let store = Store::open(&temp_dir().join("journal.db")).await.unwrap();
    let (journal, _writer) = store.journal(config.retention()).unwrap();
    Gateway::new(&config, journal, store).await.unwrap_err().to_string()
}

/// A gateway with a real journal, in front of mock providers.
pub struct Setup<M> {
    pub api: Router,
    pub store: Store,
    /// The test's directory, which holds the journal and which `$DIR` names in the
    /// configuration.
    pub dir: PathBuf,
    /// What the test keeps of its mock provider.
    pub mock: M,
    /// The limits that the providers report, as the dashboard sees them.
    pub limits: Limits,
    /// The prices that providers publish for their keys, as the dashboard sees them.
    pub prices: FetchedPrices,
    /// The routing models that some provider names, if the benchmarks are configured.
    pub routers: Vec<Recommender>,
    /// The providers whose key is a sign-in, as the dashboard sees them.
    pub sign_ins: SignIns,
    writer: tokio::task::JoinHandle<()>,
}

impl<M> Setup<M> {
    pub async fn new(mock: M, dir: PathBuf, config: &str) -> Self {
        let config = config.replace("$DIR", &dir.display().to_string());
        let config = Config::parse(&config, Source::Builtin).unwrap();
        let store = Store::open(&dir.join("journal.db")).await.unwrap();
        let (journal, writer) = store.journal(config.retention()).unwrap();
        let gateway = Gateway::new(&config, journal, store.clone()).await.unwrap();
        Self {
            limits: gateway.limits(),
            prices: gateway.fetched_prices(),
            routers: gateway.routers(),
            sign_ins: gateway.sign_ins(),
            api: slopfarm_downstream::router(gateway),
            store,
            dir,
            mock,
            writer: tokio::spawn(writer),
        }
    }

    /// The routing model of this name.
    pub fn router(&self, name: &str) -> &Recommender {
        let router = self.routers.iter().find(|router| router.model().name() == name);
        router.unwrap_or_else(|| panic!("no provider names {name}"))
    }

    pub async fn send(&self, request: Request<Body>) -> Response {
        self.api.clone().oneshot(request).await.unwrap()
    }

    /// Sends a request, with a client's key if given.
    pub async fn call(&self, method: Method, path: &str, key: Option<&str>, body: Body) -> Response {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(key) = key {
            request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        self.send(request.body(body).unwrap()).await
    }

    /// Posts a body to the chat completions endpoint, with a client's key if given.
    pub async fn post(&self, key: Option<&str>, body: &Value) -> Response {
        let body = Body::from(body.to_string());
        self.call(Method::POST, "/v1/chat/completions", key, body).await
    }

    /// The key of a client, from its file in the test's directory.
    pub fn key(&self, file: &str) -> String {
        std::fs::read_to_string(self.dir.join(file)).unwrap().trim().to_owned()
    }

    /// Asks a model to say hi, with a client's key if given.
    pub async fn chat(&self, key: Option<&str>, model: &str, stream: bool) -> Response {
        let body = json!({"model": model, "stream": stream, "messages": [{"role": "user", "content": "Say hi"}]});
        self.post(key, &body).await
    }

    /// The text of a model's answer to a message, whole or streamed.
    pub async fn say(&self, model: &str, message: &str, stream: bool) -> String {
        let body = json!({"model": model, "stream": stream, "messages": [{"role": "user", "content": message}]});
        let response = self.post(None, &body).await;
        assert_eq!(response.status(), StatusCode::OK);
        match stream {
            true => streamed_text(&chunks(&text(response).await), 0),
            false => json(response).await["choices"][0]["message"]["content"]
                .as_str()
                .unwrap()
                .to_owned(),
        }
    }

    /// Asks a model to say hi, without a key, and reads the whole answer, which finishes
    /// the request and charges its cost.
    pub async fn complete(&self, model: &str, stream: bool) -> Response {
        let (parts, body) = self.chat(None, model, stream).await.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        Response::from_parts(parts, Body::from(bytes))
    }

    /// The models listed for a client's key, or without one.
    pub async fn models(&self, key: Option<&str>) -> Vec<Value> {
        let body = json(self.call(Method::GET, "/v1/models", key, Body::empty()).await).await;
        body["data"].as_array().unwrap().clone()
    }

    /// The IDs of the models listed for a client's key, or without one.
    pub async fn model_ids(&self, key: Option<&str>) -> Vec<String> {
        let models = self.models(key).await;
        models.iter().map(|m| m["id"].as_str().unwrap().to_owned()).collect()
    }

    /// Stops the gateway; the journal, oldest record first.
    pub async fn records(self) -> Vec<Record> {
        drop(self.api);
        self.writer.await.unwrap();
        let records = self.store.recent(1000).await.unwrap();
        records.into_iter().rev().map(|(_, record)| record).collect()
    }

    /// Stops the gateway; the journal's requests, oldest first, each with its attempts as
    /// the journal numbers them: the attempt's number, the one it judged if it is the
    /// judge's, and the attempt.
    pub async fn requests(self) -> Vec<(Record, Vec<(u32, Option<u32>, Attempt)>)> {
        let store = self.store.clone();
        self.records().await;
        let mut requests = Vec::new();
        for (id, record) in store.recent(1000).await.unwrap().into_iter().rev() {
            requests.push((record, store.attempts(id).await.unwrap()));
        }
        requests
    }
}

pub async fn text(response: Response) -> String {
    String::from_utf8(response.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

pub async fn json(response: Response) -> Value {
    serde_json::from_str(&text(response).await).unwrap()
}

/// The seconds that a response asks to wait before trying again.
pub fn retry_after(response: &Response) -> u64 {
    response.headers()[header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap()
}

/// What `read` gives once `done` holds for it, read every 20 ms; fails after 5 seconds.
pub async fn eventually<T: Debug>(read: impl AsyncFn() -> T, done: impl Fn(&T) -> bool) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let value = read().await;
        if done(&value) {
            return value;
        }
        assert!(Instant::now() < deadline, "not yet after 5 seconds: {value:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The data of each server-sent event of a body.
pub fn events(body: &str) -> Vec<&str> {
    body.split_terminator("\n\n")
        .filter_map(|e| e.strip_prefix("data: "))
        .collect()
}

/// The JSON of each event of a stream, without `[DONE]`.
pub fn chunks(body: &str) -> Vec<Value> {
    (events(body).into_iter())
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

/// The text that a stream's chunks give one choice.
pub fn streamed_text(chunks: &[Value], index: u64) -> String {
    (chunks.iter())
        .flat_map(|c| c["choices"].as_array().cloned().unwrap_or_default())
        .filter(|c| c["index"] == index)
        .filter_map(|c| c["delta"]["content"].as_str().map(str::to_owned))
        .collect()
}

/// How many tokens slopfarm counts for a request of text: its texts and the names of its
/// fields.
pub fn own_tokens(value: &Value) -> u64 {
    match value {
        Value::String(text) => slopfarm_tokenizer::count(text),
        Value::Array(items) => items.iter().map(own_tokens).sum(),
        Value::Object(fields) => (fields.iter())
            .map(|(name, value)| slopfarm_tokenizer::count(name) + own_tokens(value))
            .sum(),
        _ => 0,
    }
}
