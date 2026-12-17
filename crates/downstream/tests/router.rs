//! The router against a fake service.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use slopfarm_downstream::{
    Answer, Deliver, Error, Generate, Limit, Limits, ModelLimits, Quotas, Reply, Service, Stored, router,
};
use slopfarm_types::{
    ChatCompletionChunk, ChatRequest, CompletionRequest, Decision, DecisionRequest, Model, ModelList, Streamed,
};
use tower::ServiceExt;

/// The endpoints that stream.
trait Streams: Streamed + Deliver<Answer = Answer<Self>> {}

impl Streams for ChatRequest {}
impl Streams for CompletionRequest {}

/// Answers with the request's `model` as the content of each chunk.
struct Echo;

impl Service for Echo {
    type Caller = String;

    fn authenticate(&self, api_key: Option<&str>) -> Result<String, Error> {
        match api_key {
            Some(key @ ("alice" | "bob")) => Ok(key.to_owned()),
            _ => Err(Error::unauthorized("who are you?")),
        }
    }

    async fn models(&self, caller: String) -> Result<ModelList, Error> {
        Ok(ModelList::new(vec![Model::new("m", caller)]))
    }

    async fn model(&self, caller: String, id: String) -> Result<Model, Error> {
        Ok(Model::new(id, caller))
    }

    async fn quotas(&self, caller: String) -> Result<Quotas, Error> {
        let Limits { key, model } = limits();
        let models = vec![ModelLimits {
            id: "m".into(),
            limits: model,
        }];
        Ok(Quotas {
            name: Some(caller),
            expires_at: None,
            limits: key,
            models,
        })
    }

    async fn stored(&self, _: String, _: Stored) -> Result<Bytes, Error> {
        Err(Error::not_found("nothing stored"))
    }
}

impl<E: Streams> Generate<E> for Echo {
    async fn generate(self: Arc<Self>, caller: String, mut request: E) -> Result<Reply<E>, Error> {
        let model = request.model_mut().clone();
        if model == "fail" {
            return Err(Error::bad_gateway("upstream is down"));
        }
        let chunk = |content: &str| -> E::Chunk {
            serde_json::from_value(
                json!({"id": "1", "choices": [{"index": 0, "delta": {"content": content}, "text": content}]}),
            )
            .unwrap()
        };
        if request.stream_mut().unwrap_or(false) {
            let mut chunks = vec![Ok(chunk(&caller)), Ok(chunk(&model))];
            if model == "break" {
                chunks.push(Err(Error::bad_gateway("lost the upstream")));
            }
            let answer = Answer::Stream(Box::pin(futures_util::stream::iter(chunks)));
            Ok(Reply {
                answer,
                ignored: Vec::new(),
                limits: Limits::default(),
            })
        } else {
            let response = json!({"id": "1", "choices": [{"index": 0, "message": {"role": "assistant", "content": model}, "text": model}]});
            Ok(Reply {
                answer: Answer::Complete(serde_json::from_value(response).unwrap()),
                ignored: vec!["seed".into()],
                limits: limits(),
            })
        }
    }
}

/// Answers each question with yes, by the caller.
impl Generate<DecisionRequest> for Echo {
    async fn generate(
        self: Arc<Self>,
        caller: String,
        request: DecisionRequest,
    ) -> Result<Reply<DecisionRequest>, Error> {
        let answers = (request.questions.into_iter())
            .map(|(name, _)| (name, json!({"type": "noul", "noul": 1.0, "by": caller})))
            .collect();
        Ok(Reply {
            answer: Decision {
                model: request.model,
                answers,
                ..Decision::default()
            },
            ignored: Vec::new(),
            limits: limits(),
        })
    }
}

/// What the complete answers count against: two budgets of the key with the same window,
/// and a window of the model's provider.
fn limits() -> Limits {
    let budget = |usd: f64, left: f64, resets_in| Limit {
        window: "5h".into(),
        seconds: Some(18_000),
        used: 1.0 - left / usd,
        used_up: left == 0.0,
        resets_in: Some(resets_in),
        limit_usd: Some(usd),
        left_usd: Some(left),
        chars_per_second: None,
    };
    let window = Limit {
        window: "5 \"hours\"".into(),
        seconds: None,
        used: 0.255,
        used_up: false,
        resets_in: Some(3600),
        limit_usd: None,
        left_usd: None,
        chars_per_second: None,
    };
    Limits {
        key: vec![budget(2.5, 2.1, 600), budget(10.0, 0.0, 30)],
        model: vec![window],
    }
}

async fn call(method: &str, path: &str, key: Option<&str>, body: &str) -> Response {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(key) = key {
        request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    router(Echo)
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap()
}

async fn text(response: Response) -> String {
    String::from_utf8(response.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

async fn json(response: Response) -> Value {
    serde_json::from_str(&text(response).await).unwrap()
}

#[tokio::test]
async fn complete_reply_is_json() {
    let response = call(
        "POST",
        "/v1/chat/completions",
        Some("alice"),
        r#"{"model":"m","messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    assert_eq!(response.headers()["slopfarm-ignored"], "seed");
    assert_eq!(json(response).await["choices"][0]["message"]["content"], "m");
}

#[tokio::test]
async fn stream_reply_is_server_sent_events() {
    let response = call(
        "POST",
        "/v1/chat/completions",
        Some("bob"),
        r#"{"model":"m","messages":[],"stream":true}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "text/event-stream");
    assert_eq!(response.headers()["x-accel-buffering"], "no");
    let body = text(response).await;
    let events: Vec<&str> = body.split_terminator("\n\n").collect();
    assert_eq!(events.len(), 3, "{body}");
    let first: ChatCompletionChunk = serde_json::from_str(events[0].strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(first.choices[0].delta.content.as_deref(), Some("bob"));
    assert_eq!(events[2], "data: [DONE]");
}

#[tokio::test]
async fn decisions_are_json() {
    let response = call(
        "POST",
        "/v1/systemone",
        Some("alice"),
        r#"{"model":"d","state":"hi","questions":{"code":{"type":"noul","instructions":"Is it code?"}}}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    assert!(response.headers().contains_key("ratelimit"));
    let decision = json(response).await;
    assert_eq!(
        decision["answers"]["code"],
        json!({"type": "noul", "noul": 1.0, "by": "alice"})
    );
    assert_eq!(decision["model"], "d");
}

#[tokio::test]
async fn legacy_completions_stream_too() {
    let response = call(
        "POST",
        "/v1/completions",
        Some("bob"),
        r#"{"model":"m","prompt":"x","stream":true}"#,
    )
    .await;
    let body = text(response).await;
    assert!(body.contains(r#""text":"bob""#), "{body}");
    assert!(body.ends_with("data: [DONE]\n\n"));
}

#[tokio::test]
async fn stream_error_becomes_an_error_event() {
    let response = call(
        "POST",
        "/v1/chat/completions",
        Some("bob"),
        r#"{"model":"break","messages":[],"stream":true}"#,
    )
    .await;
    let body = text(response).await;
    let last = body.split_terminator("\n\n").last().unwrap();
    let error: Value = serde_json::from_str(last.strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(error["error"]["message"], "lost the upstream");
    assert!(!body.contains("[DONE]"));
}

#[tokio::test]
async fn errors_are_openai_shaped() {
    let response = call("POST", "/v1/chat/completions", None, r#"{"model":"m","messages":[]}"#).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(json(response).await["error"]["type"], "authentication_error");

    let response = call(
        "POST",
        "/v1/chat/completions",
        Some("alice"),
        r#"{"model":"m","messages":"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json(response).await;
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("invalid request body")
    );

    let response = call(
        "POST",
        "/v1/chat/completions",
        Some("alice"),
        r#"{"model":"fail","messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(json(response).await["error"]["message"], "upstream is down");

    let response = call("POST", "/v1/chat/completions", Some("alice"), r#"{"messages":[]}"#).await;
    let message = json(response).await["error"]["message"].as_str().unwrap().to_owned();
    assert!(message.contains("missing field `model`"), "{message}");

    let response = call("POST", "/v1/embeddings", Some("alice"), "{}").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(json(response).await["error"]["type"], "not_found_error");

    let response = call("PUT", "/v1/chat/completions", Some("alice"), "").await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(json(response).await["error"]["type"], "invalid_request_error");
}

#[tokio::test]
async fn models_are_listed_for_the_caller() {
    let response = call("GET", "/v1/models", Some("alice"), "").await;
    assert_eq!(json(response).await["data"][0]["owned_by"], "alice");
}

/// Each limit is a policy named by what it limits and its window, a budget in millionths
/// of a USD and a provider's window in percent. Equal names get a number.
#[tokio::test]
async fn limits_become_rate_limit_headers() {
    let response = call(
        "POST",
        "/v1/chat/completions",
        Some("alice"),
        r#"{"model":"m","messages":[]}"#,
    )
    .await;
    assert_eq!(
        response.headers()["ratelimit-policy"],
        r#""key 5h";q=2500000;qu="usd-micros";w=18000, "key 5h 2";q=10000000;qu="usd-micros";w=18000, "model 5 \"hours\"";q=100;qu="percent""#
    );
    assert_eq!(
        response.headers()["ratelimit"],
        r#""key 5h";a=2100000;w=600, "key 5h 2";a=0;w=30, "model 5 \"hours\"";a=74;w=3600"#
    );
    let streamed = call(
        "POST",
        "/v1/chat/completions",
        Some("bob"),
        r#"{"model":"m","messages":[],"stream":true}"#,
    )
    .await;
    assert!(!streamed.headers().contains_key("ratelimit"), "no limits, no headers");
}

#[tokio::test]
async fn quotas_are_listed_for_the_caller() {
    let quotas = json(call("GET", "/v1/quotas", Some("alice"), "").await).await;
    assert_eq!(quotas["name"], "alice");
    assert!(quotas.get("expires_at").is_none(), "{quotas}");
    assert_eq!(quotas["limits"][0]["left_usd"], 2.1);
    assert_eq!(
        quotas["models"][0],
        json!({"id": "m", "limits": [{"window": "5 \"hours\"", "used": 0.255, "used_up": false, "resets_in": 3600}]})
    );
    let refused = call("GET", "/v1/quotas", None, "").await;
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
}

/// A service whose streams never produce anything and report when they are dropped.
struct Silent(Arc<AtomicBool>);

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl<E: Streams> Generate<E> for Silent {
    async fn generate(self: Arc<Self>, _: (), _: E) -> Result<Reply<E>, Error> {
        Ok(Reply {
            answer: Answer::Stream(self.pending()),
            ignored: Vec::new(),
            limits: Limits::default(),
        })
    }
}

impl Generate<DecisionRequest> for Silent {
    async fn generate(self: Arc<Self>, _: (), _: DecisionRequest) -> Result<Reply<DecisionRequest>, Error> {
        std::future::pending().await
    }
}

impl Service for Silent {
    type Caller = ();

    fn authenticate(&self, _: Option<&str>) -> Result<(), Error> {
        Ok(())
    }

    async fn models(&self, _: ()) -> Result<ModelList, Error> {
        Ok(ModelList::new(vec![]))
    }

    async fn model(&self, _: (), id: String) -> Result<Model, Error> {
        Err(Error::not_found(id))
    }

    async fn quotas(&self, _: ()) -> Result<Quotas, Error> {
        Err(Error::not_found("no quotas"))
    }

    async fn stored(&self, _: (), _: Stored) -> Result<Bytes, Error> {
        Err(Error::not_found("nothing stored"))
    }
}

impl Silent {
    fn pending<T: Send + 'static>(&self) -> slopfarm_downstream::Chunks<T> {
        let flag = DropFlag(self.0.clone());
        let chunks = futures_util::stream::pending::<Result<T, Error>>().map(move |c| {
            let _ = &flag;
            c
        });
        Box::pin(chunks)
    }
}

#[tokio::test(start_paused = true)]
async fn idle_streams_get_keep_alive_comments_and_disconnects_cancel() {
    let dropped = Arc::new(AtomicBool::new(false));
    let request = Request::post("/v1/chat/completions")
        .body(Body::from(r#"{"model":"m","messages":[],"stream":true}"#))
        .unwrap();
    let response = router(Silent(dropped.clone())).oneshot(request).await.unwrap();
    let mut body = response.into_body();

    for _ in 0..2 {
        let started = tokio::time::Instant::now();
        let frame = body.frame().await.unwrap().unwrap();
        assert_eq!(frame.into_data().unwrap(), ": keep-alive\n\n");
        assert_eq!(started.elapsed(), Duration::from_secs(15));
    }

    assert!(!dropped.load(Ordering::SeqCst));
    // The consumer goes away: hyper drops the body.
    drop(body);
    assert!(dropped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn oversized_bodies_are_refused() {
    let body = format!(r#"{{"model":"m","messages":[],"pad":"{}"}}"#, "x".repeat(65 << 20));
    let response = call("POST", "/v1/chat/completions", Some("alice"), &body).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(json(response).await["error"]["type"], "invalid_request_error");
}

/// A request without a key is refused before its body is read.
#[tokio::test]
async fn bodies_are_read_after_the_key_is_checked() {
    for path in ["/v1/chat/completions", "/v1/chat/completions/x"] {
        let endless = futures_util::stream::pending::<Result<Bytes, std::io::Error>>();
        let request = Request::post(path).body(Body::from_stream(endless)).unwrap();
        let response = tokio::time::timeout(Duration::from_secs(5), router(Echo).oneshot(request)).await;
        assert_eq!(response.expect(path).unwrap().status(), StatusCode::UNAUTHORIZED);
    }
}

#[test]
fn retry_after_becomes_a_header() {
    use axum::response::IntoResponse;
    let mut error = Error::new(StatusCode::TOO_MANY_REQUESTS, "rate_limit_error", "slow down");
    error.retry_after = Some(Duration::from_millis(11_200));
    let response = error.into_response();
    assert_eq!(response.headers()[header::RETRY_AFTER], "12");
}
