//! The gateway between the consumer API and a mock provider, with a real journal.

mod common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use slopfarm_core::{Config, Gateway, Source, Store};

use common::{Setup, json, serve, sse, temp_dir, text};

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

/// A gateway in front of the provider, with more configuration.
async fn setup(extra_config: &str) -> Setup<Seen> {
    let seen = Seen::default();
    let base = serve(provider(seen.clone())).await;
    let dir = temp_dir();
    std::fs::write(dir.join("upstream.key"), "upstream-secret\n").unwrap();
    let config = format!(
        "[providers.mock]\nbase_url = \"{base}\"\napi_key_file = \"$DIR/upstream.key\"\nheaders = {{ \"X-Title\" = \"slopfarm\" }}\n\
         [aliases]\nfast = \"mock/small\"\n{extra_config}"
    );
    Setup::new(seen, dir, &config).await
}

fn chat(model: &str) -> Value {
    json!({"model": model, "messages": [{"role": "user", "content": "hi"}], "top_k": 5})
}

#[tokio::test]
async fn passes_requests_and_answers_through() {
    let setup = setup("").await;
    let response = setup.post(None, &chat("mock/big")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json(response).await;
    assert_eq!(body["choices"][0]["message"]["content"], "Hello");
    assert_eq!(body["provider_specific"], true);

    let (headers, request) = setup.mock.last();
    assert_eq!(headers[header::AUTHORIZATION], "Bearer upstream-secret");
    assert_eq!(headers["x-title"], "slopfarm");
    assert_eq!(
        request,
        json!({"model": "big", "messages": [{"role": "user", "content": "hi"}], "top_k": 5})
    );

    let response = setup.post(None, &chat("fast")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(setup.mock.last().1["model"], "small");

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
    let setup = setup("").await;
    let mut request = chat("mock/big");
    request["stream"] = json!(true);
    let body = text(setup.post(None, &request).await).await;
    assert_eq!(
        setup.mock.last().1["stream_options"]["include_usage"],
        true,
        "the gateway always asks for usage"
    );
    assert!(!body.contains("usage"), "{body}");
    assert_eq!(body.matches("data: ").count(), 3, "{body}");
    assert!(body.ends_with("data: [DONE]\n\n"));

    request["stream_options"] = json!({"include_usage": true});
    let body = text(setup.post(None, &request).await).await;
    assert!(body.contains("\"prompt_tokens\":7"), "{body}");

    let records = setup.records().await;
    for r in &records {
        assert_eq!((r.status, r.stream, r.completion_tokens), (200, true, Some(3)));
        assert!(r.ttft.is_some() && r.ttft <= Some(r.duration));
    }
}

#[tokio::test]
async fn unknown_models_are_not_found() {
    let setup = setup("").await;
    for model in ["gpt-5", "nope/gpt-5"] {
        let response = setup.post(None, &chat(model)).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(json(response).await["error"]["code"], "model_not_found");
    }
}

#[tokio::test]
async fn unreachable_providers_are_bad_gateways() {
    let setup = setup("[providers.down]\nbase_url = \"http://127.0.0.1:9/v1\"").await;
    let response = setup.post(None, &chat("down/x")).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = text(response).await;
    assert!(body.contains("cannot reach the upstream endpoint"), "{body}");
    assert_eq!(setup.records().await[0].status, 502);
}

#[tokio::test]
async fn models_of_all_providers() {
    let setup = setup("[providers.down]\nbase_url = \"http://127.0.0.1:9/v1\"").await;
    let body = json(
        setup
            .send(Request::get("/v1/models").body(Body::empty()).unwrap())
            .await,
    )
    .await;
    let ids: Vec<_> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["fast", "mock/big", "mock/small"]);
}

/// Several accounts of a provider, each configured as a provider of its own, behind an
/// alias with a `*`: a model of the first account, else the same model of the next.
#[tokio::test]
async fn an_alias_with_a_star_tries_each_account() {
    let setup = setup(
        "\"acct/*\" = [\"down/*\", \"mock/*\"]\n\"m/*\" = \"mock/*\"\n\"m/s*\" = \"mock/big\"\n\
         [providers.down]\nbase_url = \"http://127.0.0.1:9/v1\"",
    )
    .await;
    assert_eq!(setup.post(None, &chat("acct/big")).await.status(), StatusCode::OK);
    assert_eq!(
        setup.mock.last().1["model"],
        "big",
        "the account's own name of the model"
    );
    assert_eq!(setup.post(None, &chat("m/small")).await.status(), StatusCode::OK);
    assert_eq!(setup.mock.last().1["model"], "big", "the most specific alias");

    let body = json(
        setup
            .send(Request::get("/v1/models").body(Body::empty()).unwrap())
            .await,
    )
    .await;
    let ids: Vec<_> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["fast", "m/big", "m/small", "mock/big", "mock/small"]);

    let records = setup.records().await;
    let first = (
        &records[0].model,
        &*records[0].provider,
        &records[0].upstream_model,
        records[0].attempts,
    );
    assert_eq!(first, (&"acct/big".to_owned(), "mock", &"big".to_owned(), 2));
}

/// Internal clients reach every provider's model as `internal/<provider>/<model>`,
/// past aliases and their own `models`; other clients do not.
#[tokio::test]
async fn internal_clients_reach_models_directly() {
    let setup = setup(
        "\"mock/small\" = \"mock/big\"\n\
         [clients.agent]\nkey_file = \"$DIR/agent\"\nmodels = [\"fast\"]\n\
         [clients.me]\nkey_file = \"$DIR/me\"\nmodels = [\"fast\"]\ninternal = true",
    )
    .await;
    let key = |name: &str| std::fs::read_to_string(setup.dir.join(name)).unwrap().trim().to_owned();
    let (agent, me) = (key("agent"), key("me"));
    let status = |key: &str, model: &str| {
        let (setup, key, model) = (&setup, key.to_owned(), model.to_owned());
        async move { setup.post(Some(&key), &chat(&model)).await.status() }
    };
    assert_eq!(status(&agent, "internal/mock/small").await, StatusCode::FORBIDDEN);
    assert_eq!(status(&me, "internal/mock/small").await, StatusCode::OK);
    assert_eq!(setup.mock.last().1["model"], "small", "past the alias of the same name");
    assert_eq!(
        status(&me, "mock/small").await,
        StatusCode::FORBIDDEN,
        "other names as `models` says"
    );
    assert_eq!(status(&me, "internal/nowhere/x").await, StatusCode::NOT_FOUND);

    let listed = |key: String| {
        let setup = &setup;
        async move {
            let request = Request::get("/v1/models").header(header::AUTHORIZATION, format!("Bearer {key}"));
            let body = json(setup.send(request.body(Body::empty()).unwrap()).await).await;
            let ids = body["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_str().unwrap().to_owned());
            ids.collect::<Vec<_>>()
        }
    };
    assert_eq!(listed(agent).await, ["fast"]);
    assert_eq!(listed(me).await, ["fast", "internal/mock/big", "internal/mock/small"]);
}

/// An internal name changes only which target answers: the request takes the common
/// path, with its secrets hidden and the budgets of its plain name counting it.
#[tokio::test]
async fn internal_names_take_the_common_path() {
    let setup = setup(
        "[clients.me]\nkey_file = \"$DIR/me\"\ninternal = true\n\
         [prices]\n\"mock/*\" = { input = 1000, output = 1000 }\n\
         [budgets.downstream]\n\"mock/small\" = { \"1m\" = 0.005 }",
    )
    .await;
    let me = std::fs::read_to_string(setup.dir.join("me")).unwrap().trim().to_owned();
    let github = format!("{}{}", "gh", "p_Zq8XkL2mN4pR6sT8vW0yA1bC3dE5fG7hJ9kM");
    let body =
        json!({"model": "internal/mock/small", "messages": [{"role": "user", "content": format!("token {github}")}]});
    assert_eq!(setup.post(Some(&me), &body).await.status(), StatusCode::OK);
    let (_, sent) = setup.mock.last();
    assert!(!sent.to_string().contains(&github), "the secret is hidden: {sent}");
    let refused = setup.post(Some(&me), &body).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(json(refused).await["error"]["code"], "budget_exceeded");
    let records = setup.records().await;
    assert_eq!(
        (records[0].model.as_str(), records[0].cost.is_some()),
        ("internal/mock/small", true)
    );
}

#[tokio::test]
async fn consumers_that_leave_are_recorded() {
    let setup = setup("").await;
    let request = json!({"model": "mock/coder", "prompt": "fn", "stream": true});
    let request = Request::post("/v1/completions").body(Body::from(request.to_string()));
    let mut body = setup.send(request.unwrap()).await.into_body();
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
        let (journal, _writer) = store.journal(config.retention()).unwrap();
        Gateway::new(&config, journal, store).unwrap_err().to_string()
    };
    assert!(invalid("[providers.x]\nbase_url = \"nope\"").contains("provider x"));
    assert!(
        invalid("[providers.x]\nbase_url = \"http://x\"\napi_key_file = \"/nonexistent\"").contains("/nonexistent")
    );
    assert!(invalid("[aliases]\na = \"nope/x\"").contains("alias a"));
    let provider = "[providers.x]\nbase_url = \"http://x\"\n";
    assert!(invalid(&format!("{provider}[aliases]\na = \"x/*\"")).contains("has a `*`"));
    assert!(invalid(&format!("{provider}[aliases]\n\"a/*/*\" = \"x/*\"")).contains("has a `*`"));
    assert!(invalid("[providers.\"a/b\"]\nbase_url = \"http://x\"").contains("contains '/'"));
    assert!(invalid("[providers.internal]\nbase_url = \"http://x\"").contains("reserved"));
    assert!(
        invalid("[providers.x]\nbase_url = \"http://x\"\ncost_multiplier = { estimated = -1 }")
            .contains("cost multiplier")
    );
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
    let (journal, writer) = store.journal(config.retention()).unwrap();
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
    let mut times = Vec::new();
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
        times.push(sent.elapsed());
    }
    send.send("data: [DONE]\n\n".into()).await.unwrap();
    assert!(chunks.next().await.is_none());
    // Nagle's algorithm and delayed ACKs would add tens of milliseconds to most chunks.
    times.sort();
    assert!(times[times.len() / 2] < Duration::from_millis(20), "{times:?}");
}
