//! Providers that lack features, behind the gateway. The mock provider rejects every
//! request that uses a feature it lacks, so a passing test shows both that the gateway
//! never sent the feature and that the consumer still got it.

mod common;

use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};

use common::{Seen, Setup, chunk, chunks, json, serve, serve_images, sse, streamed_text, temp_dir, text};

/// A provider that lacks the features named in `lacks` and rejects requests using them.
#[derive(Clone, Default)]
struct Limited {
    lacks: Vec<&'static str>,
    seen: Seen,
}

fn rejection(feature: &str) -> Response {
    let error = json!({"error": {"message": format!("unsupported: {feature}"), "type": "invalid_request_error"}});
    (StatusCode::BAD_REQUEST, axum::Json(error)).into_response()
}

fn delta(delta: Value) -> Value {
    chunk("m", json!([{"index": 0, "delta": delta}]))
}

impl Limited {
    fn used(body: &Value) -> Vec<&'static str> {
        let checks: [(&str, bool); 10] = [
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
            ("remote_images", body["messages"].to_string().contains(r#""url":"http"#)),
        ];
        checks.into_iter().filter(|(_, on)| *on).map(|(name, _)| name).collect()
    }

    fn chat(self, headers: HeaderMap, body: Value) -> Response {
        self.seen.push(headers, body.clone());
        if let Some(feature) = Self::used(&body).into_iter().find(|f| self.lacks.contains(f)) {
            return rejection(feature);
        }
        let usage = json!({"prompt_tokens": 5, "completion_tokens": 7, "total_tokens": 12});
        let tools = body["model"] == "tools";
        if body["stream"] == true {
            let mut events = if tools {
                vec![
                    delta(
                        json!({"role": "assistant", "tool_calls": [{"index": 0, "id": "a", "type": "function", "function": {"name": "f", "arguments": "{\"x\":"}}]}),
                    ),
                    delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": "1}"}}]})),
                    delta(
                        json!({"tool_calls": [{"index": 1, "id": "b", "type": "function", "function": {"name": "g", "arguments": "{}"}}]}),
                    ),
                ]
            } else {
                ["Hel", "lo E", "ND wo", "rld"]
                    .iter()
                    .map(|piece| delta(json!({"content": piece})))
                    .collect()
            };
            let mut last = delta(json!({}));
            last["choices"][0]["finish_reason"] = json!(if tools { "tool_calls" } else { "stop" });
            if body["model"] == "usage-on-last" {
                // Some providers attach usage to the last content chunk.
                last["usage"] = usage.clone();
            }
            events.push(last);
            if body["stream_options"]["include_usage"] == true && body["model"] != "usage-on-last" {
                let mut usage_only = chunk("m", json!([]));
                usage_only["usage"] = usage;
                events.push(usage_only);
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

    fn router(self) -> Router {
        Router::new().route(
            "/v1/chat/completions",
            post(move |h: HeaderMap, b: axum::Json<Value>| std::future::ready(self.clone().chat(h, b.0))),
        )
    }
}

/// A gateway in front of a provider `limited` that lacks `lacks`, declared in the
/// configuration with `provider` (TOML lines for the provider), and a provider `full`
/// that has everything.
async fn setup(lacks: &[&'static str], provider: &str, extra: &str) -> Setup<Limited> {
    let limited = Limited {
        lacks: lacks.to_vec(),
        ..Limited::default()
    };
    let limited_base = serve(limited.clone().router()).await;
    let full_base = serve(Limited::default().router()).await;
    let dir = temp_dir();
    std::fs::write(dir.join("key"), "secret").unwrap();
    let declared = lacks.iter().map(|f| format!("\"{f}\"")).collect::<Vec<_>>().join(", ");
    let config = format!(
        "image_networks = [\"127.0.0.0/8\"]\n[providers.limited]\nbase_url = \"{limited_base}\"\napi_key_file = \"$DIR/key\"\nlacks = [{declared}]\n{provider}\n\
         [providers.full]\nbase_url = \"{full_base}\"\n{extra}"
    );
    Setup::new(limited, dir, &config).await
}

fn request(model: &str, extra: Value) -> Value {
    let mut body = json!({"model": format!("limited/{model}"), "messages": [{"role": "user", "content": "hi"}]});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    body
}

async fn json_of(response: Response) -> Value {
    let status = response.status();
    let body = text(response).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    serde_json::from_str(&body).unwrap()
}

/// The JSON of each event of a stream, without `[DONE]`.
async fn events(response: Response) -> Vec<Value> {
    let status = response.status();
    let body = text(response).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.ends_with("data: [DONE]\n\n"), "{body}");
    chunks(&body)
}

#[tokio::test]
async fn streams_from_a_provider_without_streaming() {
    let setup = setup(&["streaming"], "", "").await;
    let events = events(setup.post(None, &request("say", json!({"stream": true}))).await).await;
    assert_eq!(streamed_text(&events, 0), "Hello END world");
    assert_eq!(events.last().unwrap()["choices"][0]["finish_reason"], "stop");
    assert!(setup.mock.seen.last().1.get("stream").is_none());
}

/// A whole answer has its usage, so a stream made of one ends with it, also where the
/// provider's own streams would not.
#[tokio::test]
async fn usage_ends_a_stream_made_of_a_whole_answer() {
    let setup = setup(&["streaming", "stream_usage"], "", "").await;
    let body = request(
        "say",
        json!({"stream": true, "stream_options": {"include_usage": true}}),
    );
    let response = setup.post(None, &body).await;
    assert_eq!(response.headers().get("slopfarm-ignored"), None);
    let events = events(response).await;
    assert_eq!(events.last().unwrap()["usage"]["total_tokens"], 12);
}

#[tokio::test]
async fn whole_answers_from_a_provider_that_only_streams() {
    let setup = setup(&["whole_answers"], "", "").await;
    let answer = json_of(setup.post(None, &request("say", json!({}))).await).await;
    assert_eq!(answer["object"], "chat.completion");
    assert_eq!(answer["choices"][0]["message"]["content"], "Hello END world");
    assert_eq!(answer["choices"][0]["finish_reason"], "stop");
    assert_eq!(answer["usage"]["total_tokens"], 12, "the gateway asked for usage");

    let answer = json_of(setup.post(None, &request("tools", json!({}))).await).await;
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
    let setup = setup(&["multiple_choices"], "", "").await;
    let answer = json_of(setup.post(None, &request("say", json!({"n": 3}))).await).await;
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
            .post(
                None,
                &request(
                    "say",
                    json!({"n": 3, "stream": true, "stream_options": {"include_usage": true}}),
                ),
            )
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

    // The copies go out at once, so a request may ask for no more than 128.
    let refused = setup.post(None, &request("say", json!({"n": 129}))).await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json(refused).await["error"]["param"], "n");

    // Copies with one seed would answer alike, so each gets its own.
    json_of(setup.post(None, &request("say", json!({"n": 3, "seed": 7}))).await).await;
    let seen = setup.mock.seen.0.lock().unwrap();
    let mut seeds: Vec<_> = seen.iter().filter_map(|(_, body)| body["seed"].as_i64()).collect();
    seeds.sort_unstable();
    assert_eq!(seeds, [7, 8, 9]);
}

#[tokio::test]
async fn stop_sequences_from_a_provider_without_them() {
    let setup = setup(&["stop"], "", "").await;
    let answer = json_of(setup.post(None, &request("say", json!({"stop": ["END"]}))).await).await;
    assert_eq!(answer["choices"][0]["message"]["content"], "Hello ");
    assert_eq!(answer["choices"][0]["finish_reason"], "stop");

    // "END" arrives split across chunks: "lo E" and "ND wo".
    let events = events(
        setup
            .post(None, &request("say", json!({"stop": "END", "stream": true})))
            .await,
    )
    .await;
    assert_eq!(streamed_text(&events, 0), "Hello ");
    let finishes: Vec<_> = events
        .iter()
        .filter_map(|e| e["choices"][0]["finish_reason"].as_str())
        .collect();
    assert_eq!(finishes, ["stop"]);
}

#[tokio::test]
async fn deprecated_functions_through_tools() {
    let setup = setup(&["functions"], "", "").await;
    let body = json!({"functions": [{"name": "f", "parameters": {"type": "object"}}], "function_call": "auto"});
    let answer = json_of(setup.post(None, &request("tools", body.clone())).await).await;
    let choice = &answer["choices"][0];
    assert_eq!(choice["message"]["function_call"]["name"], "f");
    assert!(choice["message"].get("tool_calls").is_none());
    assert_eq!(choice["finish_reason"], "function_call");
    assert_eq!(setup.mock.seen.last().1["tools"][0]["function"]["name"], "f");

    let mut stream = body;
    stream["stream"] = json!(true);
    let events = events(setup.post(None, &request("tools", stream)).await).await;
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
    let setup = setup(&["parallel_tool_calls"], "", "").await;
    let answer = json_of(
        setup
            .post(None, &request("tools", json!({"parallel_tool_calls": false})))
            .await,
    )
    .await;
    assert_eq!(
        answer["choices"][0]["message"]["tool_calls"].as_array().unwrap().len(),
        1
    );
    let events = events(
        setup
            .post(
                None,
                &request("tools", json!({"parallel_tool_calls": false, "stream": true})),
            )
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
async fn hints_are_left_out_and_reported() {
    let setup = setup(&["seed", "reasoning_effort"], "", "").await;
    let response = setup
        .post(None, &request("say", json!({"seed": 3, "reasoning_effort": "high"})))
        .await;
    assert_eq!(response.headers()["slopfarm-ignored"], "seed, reasoning_effort");
    json_of(response).await;
}

#[tokio::test]
async fn what_cannot_be_emulated_is_refused_or_routed_elsewhere() {
    let setup = setup(
        &["logprobs"],
        "",
        "[aliases]\nprecise = [\"limited/say\", \"full/say\"]",
    )
    .await;
    let response = setup.post(None, &request("say", json!({"logprobs": true}))).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json(response).await;
    assert_eq!(body["error"]["code"], "unsupported_feature");
    assert_eq!(body["error"]["param"], "logprobs");
    assert!(setup.mock.seen.0.lock().unwrap().is_empty(), "nothing was sent");

    let body = json!({"model": "precise", "logprobs": true, "messages": [{"role": "user", "content": "hi"}]});
    let answer = json_of(setup.post(None, &body).await).await;
    assert_eq!(answer["choices"][0]["message"]["content"], "Hello END world");
    // An attempt begins only once the request is ready to go.
    let records = setup.records().await;
    let attempts: Vec<_> = records.iter().map(|r| (r.attempts, &*r.provider)).collect();
    assert_eq!(attempts, [(0, ""), (1, "full")]);
}

/// An alias goes only to the targets that can serve a request: here the one that can is
/// past its budget, which is what the consumer hears.
#[tokio::test]
async fn an_alias_tries_only_the_targets_that_can_serve_the_request() {
    let extra = "[aliases]\nlate = [\"full/blocked\", \"limited/say\"]\n\
                 [prices]\n\"full/blocked\" = { input = 1, output = 1 }\n\
                 [budgets.upstream]\n\"full/blocked\" = { \"1m\" = 0 }";
    let setup = setup(&["logprobs"], "", extra).await;
    let body = json!({"model": "late", "logprobs": true, "messages": [{"role": "user", "content": "hi"}]});
    let response = setup.post(None, &body).await;
    let body = json(response).await;
    assert_eq!(body["error"]["code"], "budget_exceeded", "{body}");
}

#[tokio::test]
async fn usage_attached_to_the_last_content_chunk_moves_to_its_own() {
    let setup = setup(&[], "", "").await;
    let events = events(
        setup
            .post(
                None,
                &request(
                    "usage-on-last",
                    json!({"stream": true, "stream_options": {"include_usage": true}}),
                ),
            )
            .await,
    )
    .await;
    let last = events.last().unwrap();
    assert_eq!(last["choices"], json!([]));
    assert_eq!(last["usage"]["total_tokens"], 12);
    assert!(events[..events.len() - 1].iter().all(|e| e["usage"].is_null()));
}

#[tokio::test]
async fn azure_takes_the_key_its_way() {
    let setup = setup(&[], "dialect = \"azure\"", "").await;
    json_of(setup.post(None, &request("say", json!({"max_tokens": 10}))).await).await;
    let (headers, sent) = setup.mock.seen.last();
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
    let setup = setup(&[], &provider, "").await;
    json_of(setup.post(None, &request("say", json!({}))).await).await;
    let (headers, _) = setup.mock.seen.last();
    assert_eq!(headers["cf-aig-authorization"], "cf-secret");
    assert_eq!(
        headers[header::AUTHORIZATION],
        "Bearer secret",
        "next to the provider key"
    );
}

#[tokio::test]
async fn image_urls_are_fetched_for_a_provider_that_takes_images_inline() {
    let images = serve_images().await;
    let setup = setup(&["remote_images"], "", "").await;
    let with_image = |url: String| {
        let content =
            json!([{"type": "text", "text": "what is this?"}, {"type": "image_url", "image_url": {"url": url}}]);
        request("say", json!({"messages": [{"role": "user", "content": content}]}))
    };
    json_of(setup.post(None, &with_image(format!("{images}/old/moved"))).await).await;
    let (_, sent) = setup.mock.seen.last();
    assert_eq!(
        sent["messages"][0]["content"][1]["image_url"]["url"], "data:image/png;base64,iVBORyBmYWtl",
        "the image behind the redirect, inline"
    );

    // The loopback of IPv6 is not among the networks of the configuration.
    let v6 = format!("http://[::1]:{}/a.png", images.rsplit(':').next().unwrap());
    for url in [format!("{images}/page"), format!("{images}/missing.png"), v6] {
        let response = setup.post(None, &with_image(url)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error = json(response).await;
        assert_eq!(error["error"]["code"], "invalid_image_url", "{error}");
    }

    // Each image is within 20 MB, but the four together are more than 64 MB: the fourth
    // is refused.
    let large = |n: u32| json!({"type": "image_url", "image_url": {"url": format!("{images}/large.png?{n}")}});
    let messages = json!([{"role": "user", "content": [large(1), large(2), large(3), large(4)]}]);
    let response = setup.post(None, &request("say", json!({"messages": messages}))).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error = json(response).await;
    assert_eq!(error["error"]["code"], "invalid_image_url");
    assert!(
        error["error"]["message"].as_str().unwrap().contains("large.png?4"),
        "{error}"
    );
}
