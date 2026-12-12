//! Decisions in System One's shape behind the gateway: they go only to decision models and
//! chats only to the others, without a request to the provider that would fail; they pass
//! through as the provider answered, with secrets hidden from it, and count against
//! budgets as chats do.

mod common;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{Map, Value, json};

use common::{Seen, Setup, completion, json, secrets, serve, temp_dir};

const DECIDER: &str = "perplexity/pplx-decider-v1.3:free";

/// OpenRouter with a chat model, and a decision model that its list names only to those
/// who ask for decision models too. It keeps every chat and decision it gets, and answers
/// each question yes, with the state, to show what it got.
fn openrouter(seen: Seen) -> Router {
    let models = |uri: Uri| async move {
        let mut data = vec![
            json!({"id": "lab/chat", "pricing": {"prompt": "0.000001", "completion": "0.000002"},
            "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]}}),
        ];
        if uri.query().is_some_and(|query| query.contains("decisions")) {
            data.push(
                json!({"id": DECIDER, "pricing": {"prompt": "0", "completion": "0"}, "supported_parameters": [],
                "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["decisions"]}}),
            );
        }
        axum::Json(json!({"data": data}))
    };
    let decisions = seen.clone();
    let decide = move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
        decisions.push(headers, body.clone());
        let answers: Map<String, Value> = (body["questions"].as_object().unwrap().keys())
            .map(|name| {
                (
                    name.clone(),
                    json!({"type": "noul", "noul": 0.97, "state": body["state"]}),
                )
            })
            .collect();
        axum::Json(
            json!({"model": format!("{DECIDER}-20261112"), "answers": answers, "id": "gen-dec-1",
            "usage": {"input_tokens": 145, "output_tokens": 3, "cost": 0.002, "is_byok": false}}),
        )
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

/// The gateway in front of the mock as OpenRouter, and as OpenAI, whose decisions take
/// another shape.
async fn gateway() -> Setup<Seen> {
    let seen = Seen::default();
    let base = serve(openrouter(seen.clone())).await;
    let config = format!(
        r#"
        hide_secrets = true
        [providers.router]
        base_url = "{base}"
        dialect = "openrouter"
        [providers.openai]
        base_url = "{base}"
        dialect = "openai"
        [budgets.downstream]
        "router/perplexity/*" = {{ "1m" = 0.001 }}
        "#
    );
    Setup::new(seen, temp_dir(), &config).await
}

impl Setup<Seen> {
    /// Asks a model whether the state is code.
    async fn decide(&self, model: &str, state: &str) -> Response {
        let body = json!({"model": model, "state": state,
            "questions": {"code": {"type": "noul", "instructions": "Is it code?"}}});
        self.call(Method::POST, "/v1/systemone", None, Body::from(body.to_string()))
            .await
    }
}

#[tokio::test]
async fn decisions_pass_through_with_secrets_hidden_and_count_against_budgets() {
    let setup = gateway().await;
    let [aws, ..] = secrets();
    let state = format!("deploy with {aws}");
    let response = setup.decide(&format!("router/{DECIDER}"), &state).await;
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
    let refused = setup.decide(&format!("router/{DECIDER}"), "hi").await;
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
    let setup = gateway().await;
    let refused = async |response: Response| {
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error = json(response).await;
        assert_eq!(error["error"]["code"], "unsupported_feature");
        error["error"]["param"].as_str().unwrap().to_owned()
    };
    // A chat model of OpenRouter, as its list says, and one of a provider without decisions.
    for model in ["router/lab/chat", "openai/lab/chat"] {
        assert_eq!(refused(setup.decide(model, "hi").await).await, "decisions", "{model}");
    }
    let chat = setup.chat(None, &format!("router/{DECIDER}"), false).await;
    assert_eq!(refused(chat).await, "chat_completions");
    assert!(setup.mock.0.lock().unwrap().is_empty(), "nothing reached the provider");
    let chat = setup.chat(None, "router/lab/chat", false).await;
    assert_eq!(chat.status(), StatusCode::OK, "and nothing cooled it down");
}
