//! Encrypted reasoning: a target gets back only the blobs that it wrote, and a blob counts
//! as the reasoning tokens that it holds, also after a restart. Against mock providers of
//! the plain dialect that answer like Meta's Muse, and a mock Artificial Analysis.

mod common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use serde_json::{Value, json};

use common::{Setup, artificial_analysis, benchmark, chunks, json, serve, sse, text};

/// The request bodies that the providers got, with the provider's name.
type Seen = Arc<Mutex<Vec<(&'static str, Value)>>>;

/// The reasoning tokens that each answer reports.
const REASONING: u64 = 207;

/// A provider of Muse that answers "Hi", whole or streamed, with its reasoning as a blob
/// of its own in `reasoning_details`, and a summary of it. `fails` providers answer 500.
fn muse(name: &'static str, fails: bool, seen: Seen) -> Router {
    let answers = Arc::new(Mutex::new(0));
    let chat = move |axum::Json(body): axum::Json<Value>| async move {
        seen.lock().unwrap().push((name, body.clone()));
        if fails {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        let n = {
            let mut answers = answers.lock().unwrap();
            *answers += 1;
            *answers
        };
        let details = json!([
            {"type": "reasoning.summary", "summary": "Greeted."},
            {"type": "reasoning.encrypted", "data": blob(name, n), "format": "openai-responses-v1"},
        ]);
        let usage = json!({"prompt_tokens": 50, "completion_tokens": REASONING + 1, "total_tokens": REASONING + 51,
            "completion_tokens_details": {"reasoning_tokens": REASONING}});
        let model = &body["model"];
        if body["stream"] == true {
            let delta = json!({"role": "assistant", "content": "Hi", "reasoning_details": details});
            let choices = json!([{"index": 0, "delta": delta, "finish_reason": "stop"}]);
            let mut last = common::chunk(model, json!([]));
            last["usage"] = usage;
            return sse([common::chunk(model, choices), last]);
        }
        let message = json!({"role": "assistant", "content": "Hi", "reasoning_details": details});
        axum::Json(
            json!({"id": "up", "object": "chat.completion", "created": 1, "model": model, "usage": usage,
            "choices": [{"index": 0, "finish_reason": "stop", "message": message}]}),
        )
        .into_response()
    };
    let list =
        || async { axum::Json(json!({"object": "list", "data": [{"id": "muse-spark-1.3", "object": "model"}]})) };
    Router::new()
        .route("/v1/models", get(list))
        .route("/v1/chat/completions", post(chat))
}

/// The `n`th blob of a provider: base64 of 2,800 characters, which slopfarm would count as
/// 280 tokens without knowing it.
fn blob(name: &str, n: u32) -> String {
    let data = format!("{name}{n}");
    data.clone() + &"A".repeat(2_800 - data.len())
}

/// A gateway with the providers `go` and `router` of Muse, `flaky` that fails, the alias
/// `muse` that tries `flaky` first, and the routing models with Go's Muse alone; in `dir`
/// if given.
async fn gateway(seen: &Seen, dir: Option<std::path::PathBuf>) -> Setup<Seen> {
    let muse_spark = benchmark("Muse Spark 1.3", "muse-spark-1-3", 52.0, 2.0, (1.0, 4.0));
    let (aa_dir, mut config) = artificial_analysis(json!([muse_spark])).await;
    for (name, fails, routing) in [
        ("go", false, "[\"slopfarm/recommended-option\"]"),
        ("router", false, "[]"),
        ("flaky", true, "[]"),
    ] {
        let url = serve(muse(name, fails, seen.clone())).await;
        config += &format!(
            "[providers.{name}]\nbase_url = \"{url}\"\nrouting_models = {routing}\n\
             models.\"muse-spark-1.3\".context = 1_000_000\n"
        );
    }
    config += r#"
        [prices]
        "go/*" = { input = 1, output = 4 }
        [aliases]
        muse = ["flaky/muse-spark-1.3", "go/muse-spark-1.3"]
        "#;
    Setup::new(seen.clone(), dir.unwrap_or(aa_dir), &config).await
}

/// A second turn after `answer`, to `model`.
fn next(model: &str, answer: &Value) -> Value {
    let said = &answer["choices"][0]["message"];
    json!({"model": model, "messages": [{"role": "user", "content": "Say hi"}, said,
        {"role": "user", "content": "Again"}]})
}

/// The `reasoning_details` of the assistant's message that each provider got, in order.
fn replayed(seen: &Seen) -> Vec<(&'static str, Value)> {
    let seen = std::mem::take(&mut *seen.lock().unwrap());
    (seen.into_iter())
        .map(|(name, body)| (name, body["messages"][1]["reasoning_details"].clone()))
        .collect()
}

/// How many tokens slopfarm counts for a request of text: its texts and the names of its
/// fields.
fn own_tokens(value: &Value) -> u64 {
    match value {
        Value::String(text) => slopfarm_tokenizer::count(text),
        Value::Array(items) => items.iter().map(own_tokens).sum(),
        Value::Object(fields) => (fields.iter())
            .map(|(name, value)| slopfarm_tokenizer::count(name) + own_tokens(value))
            .sum(),
        _ => 0,
    }
}

#[tokio::test]
async fn a_target_gets_back_only_the_blobs_it_wrote() {
    let seen = Seen::default();
    let setup = gateway(&seen, None).await;
    let first = json(setup.complete("go/muse-spark-1.3", false).await).await;
    let details = first["choices"][0]["message"]["reasoning_details"].clone();
    assert_eq!(details[1]["data"], blob("go", 1), "{first}");
    let summary = json!([details[0]]);
    replayed(&seen);

    // Go reads its blob; OpenRouter gets the summary alone.
    for model in ["go/muse-spark-1.3", "router/muse-spark-1.3"] {
        let response = setup.post(None, &next(model, &first)).await;
        assert_eq!(response.status(), StatusCode::OK, "{}", text(response).await);
    }
    assert_eq!(replayed(&seen), [("go", details.clone()), ("router", summary.clone())]);

    // The target that fails gets no blob, and the next one its own.
    let response = setup.post(None, &next("muse", &first)).await;
    assert_eq!(response.status(), StatusCode::OK, "{}", text(response).await);
    assert_eq!(replayed(&seen), [("flaky", summary.clone()), ("go", details.clone())]);

    // A blob that slopfarm did not deliver goes to no target; without the summary, the
    // details go too.
    let mut unknown = next("go/muse-spark-1.3", &first);
    unknown["messages"][1]["reasoning_details"] = json!([{"type": "reasoning.encrypted", "data": blob("other", 1)}]);
    let response = setup.post(None, &unknown).await;
    assert_eq!(response.status(), StatusCode::OK, "{}", text(response).await);
    assert_eq!(replayed(&seen), [("go", Value::Null)]);

    // A streamed blob counts as delivered too, and the dashboard counts the blobs of Go.
    let streamed = text(setup.complete("go/muse-spark-1.3", true).await).await;
    let chunks = chunks(&streamed);
    let answer = json!({"choices": [{"message": chunks[0]["choices"][0]["delta"]}]});
    assert_eq!(
        answer["choices"][0]["message"]["reasoning_details"][1]["data"],
        blob("go", 5)
    );
    replayed(&seen);
    let response = setup.post(None, &next("go/muse-spark-1.3", &answer)).await;
    assert_eq!(response.status(), StatusCode::OK, "{}", text(response).await);
    let got = replayed(&seen);
    assert_eq!(got[0].1[1]["data"], blob("go", 5), "{got:?}");
    let status = setup.router("slopfarm/recommended-option").status();
    let blobs: Vec<_> = (status.pools[0].candidates.iter())
        .map(|c| (c.candidate.target(), c.blobs))
        .collect();
    assert_eq!(blobs, [("go/muse-spark-1.3".to_owned(), 6)]);
}

#[tokio::test]
async fn a_blob_counts_as_the_reasoning_tokens_it_holds() {
    let seen = Seen::default();
    let setup = gateway(&seen, None).await;
    let first = json(setup.complete("slopfarm/recommended-option", false).await).await;
    // The routing model shows the reasoning that Muse reported along with what it counts
    // of the answer.
    let usage = &first["usage"];
    assert_eq!(
        usage["completion_tokens"],
        slopfarm_tokenizer::count("Hi") + REASONING,
        "{first}"
    );
    assert_eq!(
        usage["completion_tokens_details"]["reasoning_tokens"], REASONING,
        "{first}"
    );

    // The next turn counts the blob as those tokens, and so it does after a restart.
    let request = next("slopfarm/recommended-option", &first);
    let mut without = request.clone();
    without["messages"][1]["reasoning_details"][1] = json!({});
    let input = own_tokens(&without) + REASONING;
    let second = json(setup.post(None, &request).await).await;
    assert_eq!(second["usage"]["prompt_tokens"], input, "{second}");
    let dir = setup.dir.clone();
    setup.records().await;
    let again = gateway(&seen, Some(dir)).await;
    replayed(&seen);
    let third = json(again.post(None, &request).await).await;
    assert_eq!(third["usage"]["prompt_tokens"], input, "{third}");
    assert_eq!(replayed(&seen)[0].1[1]["data"], blob("go", 1), "Go gets its blob back");
}
