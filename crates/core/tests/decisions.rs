//! Decisions in System One's shape behind the gateway: they go only to decision models and
//! chats only to the others, without a request to the provider that would fail; they pass
//! through as the provider answered, with secrets hidden from it, and count against
//! budgets as chats do. With DecisionBench, the routing model picks among the decision
//! models that it scores at least a floor and that take a decision, and one that declined
//! every question refused it.

mod common;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{Map, Value, json};
use slopfarm_upstream::Feature;

use common::{Seen, Setup, artificial_analysis, benchmark, completion, json, secrets, serve};

const DECIDER: &str = "perplexity/pplx-decider-v1.3:free";
/// The same model for pay, which takes no images and only 4,096 tokens.
const PAID: &str = "perplexity/pplx-decider-v1.3";
const RECOMMENDED: &str = "slopfarm/recommended-option";

/// OpenRouter with a chat model, and decision models that its list names only to those
/// who ask for decision models too. It keeps every chat and decision it gets, and answers
/// each question yes, with the state, to show what it got; the free model declines every
/// question about the state `decline`.
fn openrouter(seen: Seen) -> Router {
    let models = |uri: Uri| async move {
        let mut data = vec![json!({"id": "lab/chat", "context_length": 1_000_000,
            "pricing": {"prompt": "0.000001", "completion": "0.000002"},
            "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]}})];
        if uri.query().is_some_and(|query| query.contains("decisions")) {
            let decider = |id: &str, price: &str, context: u64, input: &[&str]| {
                json!({"id": id, "context_length": context, "pricing": {"prompt": price, "completion": "0"},
                "supported_parameters": [],
                "architecture": {"input_modalities": input, "output_modalities": ["decisions"]}})
            };
            data.extend([
                // It takes more tokens than the routing model gives a decision.
                decider(DECIDER, "0", 262_144, &["text", "image"]),
                decider(PAID, "0.00000002", 4_096, &["text"]),
                // No routing model knows how many tokens it takes.
                decider("liquid/d1.2", "0.00000002", 0, &["text", "image"]),
                // DecisionBench scores it less than the floor.
                decider("baseten/joey-1", "0.00000001", 32_768, &["text"]),
                // DecisionBench does not score it.
                decider("lab/unscored", "0.00000001", 32_768, &["text"]),
            ]);
        }
        axum::Json(json!({"data": data}))
    };
    let decisions = seen.clone();
    let decide = move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
        decisions.push(headers, body.clone());
        let declines = body["model"] == DECIDER && body["state"] == "decline";
        let answers: Map<String, Value> = (body["questions"].as_object().unwrap().keys())
            .map(|name| match declines {
                true => (name.clone(), json!({"type": "refusal"})),
                false => (
                    name.clone(),
                    json!({"type": "noul", "noul": 0.97, "state": body["state"]}),
                ),
            })
            .collect();
        axum::Json(json!({"model": body["model"], "answers": answers, "id": "gen-dec-1",
            "usage": {"input_tokens": 145, "output_tokens": 3, "cost": 0.002, "is_byok": false}}))
    };
    let chat = move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
        seen.push(headers, body.clone());
        completion(&body["model"], "hi", Value::Null)
    };
    Router::new()
        .route("/v1/models", get(models))
        .route("/v1/systemone", post(decide))
        .route("/v1/chat/completions", post(chat))
}

/// DecisionBench's leaderboard, as on 2026-12-11; it scores one model on some benchmarks
/// only. The configuration that names it, with the floor.
async fn decision_bench(floor: f64) -> String {
    let model = |slug: &str, label: &str, score: f64, rank: Option<u32>| {
        json!({"slug": slug, "label": label, "vendor": "Lab", "score": score,
            "rankAllVersions": rank})
    };
    let board = json!({"models": [
        model("perplexity/pplx-decider-v1.3", "Decider V1.3", 79.6, Some(5)),
        model("liquid/d1.2", "d1.2", 70.1, Some(16)),
        model("baseten/joey-1", "Joey 1", 27.7, Some(37)),
        model("lab/unscored", "Unscored", 90.0, None),
    ]});
    let leaderboard = move || async move { axum::Json(board) };
    let base = serve(Router::new().route("/leaderboard.json", get(leaderboard))).await;
    let url = format!("{}/leaderboard.json", base.trim_end_matches("/v1"));
    format!("[decision_bench]\nurl = \"{url}\"\n[recommended_option]\ndecisions = {{ floor = {floor} }}\n")
}

/// The gateway in front of the mock as OpenRouter, and as OpenAI, whose decisions take
/// another shape; with the routing model, for which Artificial Analysis scores the chat
/// model and DecisionBench, with a floor if one is given, the decision models; and an
/// alias that tries the free decision model first.
async fn gateway(floor: Option<f64>) -> Setup<Seen> {
    let seen = Seen::default();
    let base = serve(openrouter(seen.clone())).await;
    let (dir, aa) = artificial_analysis(json!([benchmark("Chat", "chat", 40.0, 1.0, (1.0, 2.0))])).await;
    let decisions = match floor {
        Some(floor) => decision_bench(floor).await,
        None => String::new(),
    };
    let config = format!(
        r#"
        hide_secrets = true
        {aa}
        {decisions}
        [providers.router]
        base_url = "{base}"
        dialect = "openrouter"
        [providers.openai]
        base_url = "{base}"
        dialect = "openai"
        [aliases]
        decide = ["router/{DECIDER}", "router/{PAID}"]
        [budgets.downstream]
        "router/perplexity/*" = {{ "1m" = 0.001 }}
        "#
    );
    Setup::new(seen, dir, &config).await
}

impl Setup<Seen> {
    /// Asks a model whether the state is code.
    async fn decide(&self, model: &str, state: impl Into<Value>) -> Response {
        let body = json!({"model": model, "state": state.into(),
            "questions": {"code": {"type": "noul", "instructions": "Is it code?"}}});
        self.call(Method::POST, "/v1/systemone", None, Body::from(body.to_string()))
            .await
    }

    /// The models that the provider got, in order.
    fn sent(&self) -> Vec<String> {
        let seen = self.mock.0.lock().unwrap();
        (seen.iter())
            .map(|(_, body)| body["model"].as_str().unwrap().to_owned())
            .collect()
    }
}

#[tokio::test]
async fn decisions_pass_through_with_secrets_hidden_and_count_against_budgets() {
    let setup = gateway(Some(60.0)).await;
    let [aws, ..] = secrets();
    let state = format!("deploy with {aws}");
    let response = setup
        .decide(&format!("internal/router/{DECIDER}"), state.as_str())
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let decision = json(response).await;
    assert_eq!(
        decision["answers"],
        json!({"code": {"type": "noul", "noul": 0.97, "state": state}})
    );
    let usage = json!({"input_tokens": 145, "output_tokens": 3, "cost": 0.002, "is_byok": false});
    assert_eq!(decision["usage"], usage);
    let (_, sent) = setup.mock.last();
    assert_eq!(sent["model"], DECIDER);
    assert!(!sent.to_string().contains(&aws), "the provider got the secret: {sent}");

    // The decision cost 0.002 USD, past the budget of 0.001.
    let refused = setup.decide(&format!("internal/router/{DECIDER}"), "hi").await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);

    let records = setup.records().await;
    let record = &records[0];
    assert_eq!((&*record.endpoint, record.status), ("/systemone", 200));
    assert_eq!(
        (record.prompt_tokens, record.completion_tokens, record.cost),
        (Some(145), Some(3), Some(0.002))
    );
    assert_eq!(record.response_id.as_deref(), Some("gen-dec-1"));
}

#[tokio::test]
async fn decisions_go_only_to_decision_models_and_chats_to_the_others() {
    let setup = gateway(Some(60.0)).await;
    let refused = async |response: Response| {
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error = json(response).await;
        assert_eq!(error["error"]["code"], "unsupported_feature");
        error["error"]["param"].as_str().unwrap().to_owned()
    };
    // A chat model of OpenRouter, as its list says, and one of a provider without decisions.
    for model in ["internal/router/lab/chat", "internal/openai/lab/chat"] {
        assert_eq!(refused(setup.decide(model, "hi").await).await, "decisions", "{model}");
    }
    let chat = setup.chat(None, &format!("internal/router/{DECIDER}"), false).await;
    assert_eq!(refused(chat).await, "chat_completions");
    assert!(setup.mock.0.lock().unwrap().is_empty(), "nothing reached the provider");
    let chat = setup.chat(None, "internal/router/lab/chat", false).await;
    assert_eq!(chat.status(), StatusCode::OK, "and nothing cooled it down");
}

#[tokio::test]
async fn the_routing_model_picks_among_the_decision_models_that_take_a_decision() {
    let setup = gateway(Some(60.0)).await;
    let image =
        json!(["Is this code?", {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}}]);
    let response = setup.decide(RECOMMENDED, image).await;
    assert_eq!(response.status(), StatusCode::OK);
    let decision = json(response).await;
    // Only the free model takes images. The answer names the model the same at every
    // provider, and counts in the routing model's tokens: decisions hold no text to count.
    assert_eq!(setup.sent(), [DECIDER]);
    assert_eq!(decision["model"], "pplx-decider-v1-3");
    let status = setup.router(RECOMMENDED).status();
    let decisions = &status.pools[1];
    assert_eq!(
        (
            decision["usage"]["input_tokens"].as_u64(),
            decision["usage"]["output_tokens"].as_u64()
        ),
        (Some(decisions.tokens), Some(0))
    );
    // A model whose context is unknown is no candidate, nor one that DecisionBench scores
    // less than the floor or not at all.
    let mut seen: Vec<_> = (decisions.candidates.iter())
        .map(|c| (c.candidate.target(), c.candidate.benchmark.as_str(), c.candidate.score))
        .collect();
    seen.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        seen,
        [
            (format!("router/{PAID}"), "Decider V1.3", 79.6),
            (format!("router/{DECIDER}"), "Decider V1.3", 79.6),
        ]
    );
    assert_eq!(
        (decisions.endpoint, decisions.scoring.floor),
        (Feature::Decisions, 60.0)
    );

    // About 5,000 tokens fit the free model alone, and over 100,000 the routing model,
    // although the free model takes them.
    let response = setup.decide(RECOMMENDED, "word ".repeat(5_000)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(setup.sent()[1], DECIDER);
    let response = setup.decide(RECOMMENDED, "word ".repeat(100_000)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error = &json(response).await["error"];
    assert_eq!(
        (&error["code"], &error["param"]),
        (&json!("context_length_exceeded"), &json!("state"))
    );
    let message = error["message"].as_str().unwrap();
    assert!(message.ends_with("takes at most 100000"), "{message}");
    let audio = json!([{"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}}]);
    let response = setup.decide(RECOMMENDED, audio).await;
    let error = &json(response).await["error"];
    assert_eq!(
        (&error["code"], &error["param"]),
        (&json!("unsupported_feature"), &json!("audio_input"))
    );
    assert_eq!(setup.sent().len(), 2, "neither reached the provider");

    // A text goes to either; a chat to the chat model.
    let response = setup.decide(RECOMMENDED, "fn main() {}").await;
    assert_eq!(json(response).await["model"], "pplx-decider-v1-3");
    let chat = setup.chat(None, RECOMMENDED, false).await;
    assert_eq!(chat.status(), StatusCode::OK);
    assert_eq!(setup.sent()[3], "lab/chat");

    // The model list says that it answers both, and takes the media and tokens of chats,
    // and the tokens of decisions in a field of its own.
    let models = setup.models(None).await;
    let listed = models.iter().find(|m| m["id"] == RECOMMENDED).unwrap();
    assert_eq!(
        listed["architecture"]["output_modalities"],
        json!(["text", "decisions"])
    );
    assert_eq!(listed["architecture"]["input_modalities"], json!(["text"]));
    assert_eq!(
        (&listed["context_length"], &listed["decision_context_length"]),
        (&json!(350_000), &json!(100_000))
    );
}

#[tokio::test]
async fn a_decision_whose_every_question_was_declined_goes_to_the_next_model() {
    let setup = gateway(Some(60.0)).await;
    let response = setup.decide("decide", "decline").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json(response).await["answers"]["code"]["noul"], 0.97);
    assert_eq!(setup.sent(), [DECIDER, PAID]);
    // Declining cooled nothing down; asked alone, the model declines, and the consumer
    // gets that as the answer, which the journal keeps as a refusal.
    let response = setup.decide(&format!("internal/router/{DECIDER}"), "decline").await;
    assert_eq!(response.status(), StatusCode::OK);
    let answer = json(response).await;
    assert_eq!(answer["answers"]["code"]["type"], "refusal", "{answer}");
    assert_eq!(setup.sent().len(), 3);
    // What the refusal cost, 0.002 USD, counts against the budget of 0.001.
    let refused = setup.decide(&format!("internal/router/{DECIDER}"), "hi").await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    let records = setup.records().await;
    let declined = &records[1];
    assert_eq!(
        (declined.status, declined.code.as_deref()),
        (200, Some("content_policy_violation"))
    );
}

#[tokio::test]
async fn without_decision_models_at_the_floor_no_decision_is_answered() {
    let setup = gateway(Some(80.0)).await;
    let response = setup.decide(RECOMMENDED, "fn main() {}").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let error = &json(response).await["error"];
    assert_eq!(error["code"], "no_model_available");
    let message = error["message"].as_str().unwrap();
    let expected = "no model for slopfarm/recommended-option takes decisions, scores at least 80 at \
        DecisionBench and states its context.";
    assert!(message.starts_with(expected), "{message}");
    assert!(setup.sent().is_empty(), "nothing reached the provider");
}

#[tokio::test]
async fn without_decisionbench_the_routing_model_takes_no_decisions() {
    let setup = gateway(None).await;
    let response = setup.decide(RECOMMENDED, "fn main() {}").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error = &json(response).await["error"];
    assert_eq!(
        (&error["code"], &error["param"]),
        (&json!("unsupported_feature"), &json!("decisions"))
    );
    assert!(setup.sent().is_empty(), "nothing reached the provider");
    let models = setup.models(None).await;
    let listed = models.iter().find(|m| m["id"] == RECOMMENDED).unwrap();
    assert_eq!(listed["architecture"]["output_modalities"], json!(["text"]));
    assert_eq!(listed.get("decision_context_length"), None);
    let pools = setup.router(RECOMMENDED).status().pools;
    let endpoints: Vec<_> = pools.iter().map(|p| p.endpoint).collect();
    assert_eq!(endpoints, [Feature::ChatCompletions]);
}
