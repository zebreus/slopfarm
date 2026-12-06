//! The routing model `slopfarm/recommended-option`, against a mock Artificial Analysis,
//! two mock OpenCode Go accounts and a mock OpenRouter.

mod common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::{get, post};
use serde_json::{Value, json};

use common::{Setup, json, serve, temp_dir};

/// The request bodies that the providers got, with the provider's name.
type Seen = Arc<Mutex<Vec<(&'static str, Value)>>>;

/// Artificial Analysis for a free key: the Pro list refuses it.
fn artificial_analysis(models: Value) -> Router {
    let pro = || async { (StatusCode::FORBIDDEN, axum::Json(json!({"error": "Pro only"}))) };
    let free = move || async move {
        axum::Json(json!({"tier": "free", "intelligence_index_version": 5,
            "pagination": {"page": 1, "page_size": 200, "total_pages": 1, "has_more": false}, "data": models}))
    };
    Router::new()
        .route("/api/v2/language/models", get(pro))
        .route("/api/v2/language/models/free", get(free))
}

/// A benchmark: Artificial Analysis's name and slug, the index, the cost of a task and
/// the input and output prices it assumes.
fn benchmark(name: &str, slug: &str, intelligence: f64, cost: f64, price: (f64, f64)) -> Value {
    json!({"id": slug, "name": name, "slug": slug, "model_creator": {"id": "lab", "name": "Lab"},
        "evaluations": {"artificial_analysis_intelligence_index": intelligence},
        "artificial_analysis_intelligence_index_cost": {"cost_per_task": {"total_cost": cost}},
        "pricing": {"price_1m_input_tokens": price.0, "price_1m_output_tokens": price.1}})
}

fn benchmarks() -> Value {
    json!([
        benchmark("Kimi K3.1 Pro (Max)", "kimi-k3-1-pro", 47.0, 3.68, (2.0, 10.0)),
        benchmark("Kimi K3.1 Pro (High)", "kimi-k3-1-pro-high", 45.0, 3.0, (2.0, 10.0)),
        benchmark("MiniMax-M4", "minimax-m4", 47.0, 1.74, (0.8, 3.1)),
        benchmark("Free One (Low)", "free-one-low", 44.0, 2.0, (1.0, 1.0)),
        benchmark("Small Model", "small-model", 30.0, 0.1, (0.1, 0.1)),
    ])
}

/// The answer of a provider.
fn answer(body: &Value) -> Value {
    json!({"id": "x", "object": "chat.completion", "created": 1, "model": body["model"],
        "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "ok"}}]})
}

/// An OpenCode Go account, below `/inference/go`, with its 5 hours used up if `used_up`.
fn go(name: &'static str, used_up: bool, seen: Seen) -> Router {
    let models = json!({"object": "list", "data": [
        {"id": "kimi-k3.1-pro", "object": "model", "type": "chat", "limit": {"context": 1_048_576},
         "cost": {"text": {"input": {"price": 2}, "output": {"price": 10}}},
         "capabilities": {"reasoning": {"effort": ["low", "high", "max"]}},
         "go": {"monthly_usage": {"go": 60}}},
        {"id": "minimax-m4", "object": "model", "type": "chat", "limit": {"context": 1_000_000},
         "cost": {"text": {"input": {"price": 0.8}, "output": {"price": 3.1}}},
         "go": {"monthly_usage": {"go": 15}}},
        {"id": "small-model", "object": "model", "type": "chat", "go": {"monthly_usage": {"go": 600}}},
    ]});
    let meter = |status: &str| json!({"status": status, "percent": 50, "resetsAt": "2099-01-01T00:00:00.000Z"});
    let usage = json!({"usage": {
        "rolling": meter(if used_up { "rate-limited" } else { "ok" }),
        "weekly": meter("ok"),
        "monthly": meter("ok"),
    }});
    let chat = move |axum::Json(body): axum::Json<Value>| async move {
        let answer = answer(&body);
        seen.lock().unwrap().push((name, body));
        axum::Json(answer)
    };
    let list = move || async move { axum::Json(models) };
    Router::new()
        .route("/inference/go/openai/v1/models", get(list.clone()))
        .route("/inference/go/v1/models", get(list))
        .route("/inference/go/v1/usage", get(move || async move { axum::Json(usage) }))
        .route("/inference/go/openai/v1/chat/completions", post(chat))
}

/// OpenRouter with Kimi paid by use, and a free model if `free`.
fn openrouter(free: bool, seen: Seen) -> Router {
    let mut data = vec![json!({"id": "moonshotai/kimi-k3.1-pro", "context_length": 1_048_576,
        "pricing": {"prompt": "0.000002", "completion": "0.00001"},
        "reasoning": {"supported_efforts": ["low", "high", "max"]},
        "supported_parameters": ["reasoning_effort", "tool_choice", "tools"]})];
    if free {
        data.push(json!({"id": "lab/free-one:free", "context_length": 1_000_000,
            "pricing": {"prompt": "0", "completion": "0"},
            "reasoning": {"supported_efforts": ["low", "high"]},
            "supported_parameters": ["reasoning_effort", "tool_choice", "tools"]}));
    }
    let key = json!({"data": {"effective_budget": null}});
    let chat = move |axum::Json(body): axum::Json<Value>| async move {
        let answer = answer(&body);
        seen.lock().unwrap().push(("router", body));
        axum::Json(answer)
    };
    Router::new()
        .route(
            "/v1/models",
            get(move || async move { axum::Json(json!({"data": data})) }),
        )
        .route("/v1/key", get(move || async move { axum::Json(key) }))
        .route("/v1/chat/completions", post(chat))
}

/// A gateway in front of the mocks, with the Go accounts in `used_up` used up and
/// OpenRouter's paid models on a budget of nothing. A plain provider on a plan lists Go's
/// models without prices; a budget counts the routing model, so they are no candidates.
async fn setup(aa: Value, used_up: &[&str], free: bool) -> Setup<Seen> {
    let seen = Seen::default();
    let base = |url: String| url.trim_end_matches("/v1").to_owned();
    let aa = base(serve(artificial_analysis(aa)).await);
    let go1 = base(serve(go("go-1", used_up.contains(&"go-1"), seen.clone())).await);
    let go2 = base(serve(go("go-2", used_up.contains(&"go-2"), seen.clone())).await);
    let router = serve(openrouter(free, seen.clone())).await;
    let config = format!(
        r#"
        [artificial_analysis]
        api_key_file = "$DIR/aa.key"
        base_url = "{aa}/api/v2"

        [providers.go-1]
        base_url = "{go1}/inference/go/openai/v1"
        dialect = "opencode"
        [providers.go-2]
        base_url = "{go2}/inference/go/openai/v1"
        dialect = "opencode"
        [providers.router]
        base_url = "{router}"
        dialect = "openrouter"
        [providers.plain]
        base_url = "{go1}/inference/go/openai/v1"
        plan = true

        [budgets.upstream]
        "router/moonshotai/*" = {{ "1d" = 0 }}
        [budgets.downstream]
        "slopfarm/recommended-option" = {{ "1d" = 100 }}
        "#
    );
    let dir = temp_dir();
    std::fs::write(dir.join("aa.key"), "aa-key\n").unwrap();
    let setup = Setup::new(seen, dir, &config).await;
    // What the providers report about their limits, as a running gateway would know it.
    setup.limits.status().await;
    setup
}

fn ask(conversation: &str, effort: Option<&str>) -> Value {
    let mut body = json!({"model": "slopfarm/recommended-option",
        "messages": [{"role": "system", "content": conversation}, {"role": "user", "content": "hi"}]});
    if let Some(effort) = effort {
        body["reasoning_effort"] = effort.into();
    }
    body
}

/// Who got the requests, with the model and effort they got.
fn got(seen: &Seen) -> Vec<(&'static str, String, Value)> {
    let seen = seen.lock().unwrap();
    (seen.iter())
        .map(|(name, body)| {
            (
                *name,
                body["model"].as_str().unwrap().to_owned(),
                body["reasoning_effort"].clone(),
            )
        })
        .collect()
}

#[tokio::test]
async fn the_cheapest_plan_model_answers_at_its_measured_effort() {
    let setup = setup(benchmarks(), &[], false).await;

    // Kimi at its highest effort, max, is the cheapest per task on Go: 3.68 / 6 against
    // MiniMax-M4's 1.74 / 1.5. OpenRouter's Kimi costs more and its budget is used up.
    let response = setup.post(None, &ask("one", Some("low"))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let ignored = response.headers()["slopfarm-ignored"].to_str().unwrap().to_owned();
    assert!(ignored.contains("reasoning_effort"), "{ignored}");
    let first = got(&setup.mock);
    assert_eq!(first.len(), 1);
    let (account, model, effort) = &first[0];
    assert!(["go-1", "go-2"].contains(account));
    assert_eq!((model.as_str(), effort), ("kimi-k3.1-pro", &json!("max")));

    // The conversation keeps its account, for the prompt cache.
    for _ in 0..5 {
        let response = setup.post(None, &ask("one", None)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key("slopfarm-ignored"));
    }
    let accounts: Vec<_> = got(&setup.mock).into_iter().map(|(account, ..)| account).collect();
    assert!(accounts.iter().all(|a| a == account), "{accounts:?}");

    // New conversations get either account.
    for conversation in 0..20 {
        setup.post(None, &ask(&conversation.to_string(), Some("high"))).await;
    }
    let got = got(&setup.mock);
    assert!(got.iter().any(|(a, ..)| *a == "go-1") && got.iter().any(|(a, ..)| *a == "go-2"));
    assert!(got.iter().all(|(a, m, _)| *a != "router" && m == "kimi-k3.1-pro"));

    let records = setup.records().await;
    assert!(
        records
            .iter()
            .all(|r| r.model == "slopfarm/recommended-option" && r.status == 200)
    );
}

#[tokio::test]
async fn a_used_up_account_leaves_the_other() {
    let setup = setup(benchmarks(), &["go-1"], false).await;
    for conversation in 0..6 {
        let response = setup.post(None, &ask(&conversation.to_string(), None)).await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let accounts: Vec<_> = got(&setup.mock).into_iter().map(|(account, ..)| account).collect();
    assert_eq!(accounts, ["go-2"; 6]);

    let status = setup.recommended.as_ref().unwrap().status().await.unwrap();
    let states: Vec<_> = (status.candidates.iter())
        .map(|c| {
            (
                c.candidate.target(),
                c.usability == slopfarm_core::Usability::Usable,
                c.best,
            )
        })
        .collect();
    assert_eq!(
        states,
        [
            ("go-2/kimi-k3.1-pro".into(), true, true),
            ("go-2/minimax-m4".into(), true, false),
            // Until the end of 2098, then until the budget's day is over.
            ("go-1/kimi-k3.1-pro".into(), false, false),
            ("go-1/minimax-m4".into(), false, false),
            ("router/moonshotai/kimi-k3.1-pro".into(), false, false),
        ]
    );
}

#[tokio::test]
async fn free_models_come_first() {
    let setup = setup(benchmarks(), &[], true).await;
    let response = setup.post(None, &ask("one", None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(got(&setup.mock), [("router", "lab/free-one:free".into(), json!("low"))]);
}

#[tokio::test]
async fn paid_models_past_their_budget_are_never_tried() {
    // Both Go accounts are used up, and the budget of OpenRouter's Kimi.
    let setup = setup(benchmarks(), &["go-1", "go-2"], false).await;
    let response = setup.post(None, &ask("one", None)).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(json(response).await["error"]["code"], "budget_exceeded");
    assert!(got(&setup.mock).is_empty());
}

#[tokio::test]
async fn long_inputs_are_refused_before_any_provider() {
    let setup = setup(benchmarks(), &[], false).await;
    let mut long = ask("one", None);
    long["messages"][1]["content"] = "word ".repeat(300_000).into();
    let response = setup.post(None, &long).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error = json(response).await;
    assert_eq!(error["error"]["code"], "context_length_exceeded");
    assert!(got(&setup.mock).is_empty());
}

#[tokio::test]
async fn without_models_over_40_nothing_answers() {
    let setup = setup(
        json!([benchmark("Small Model", "small-model", 30.0, 0.1, (0.1, 0.1))]),
        &[],
        false,
    )
    .await;
    let response = setup.post(None, &ask("one", None)).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(response).await["error"]["code"], "no_model_available");
    assert!(got(&setup.mock).is_empty());
}

#[tokio::test]
async fn the_model_list_has_it() {
    let setup = setup(benchmarks(), &[], false).await;
    let get = |path: &str| axum::http::Request::get(path).body(axum::body::Body::empty()).unwrap();
    let list = json(setup.send(get("/v1/models")).await).await;
    let listed = (list["data"].as_array().unwrap().iter()).find(|m| m["id"] == "slopfarm/recommended-option");
    assert_eq!(listed.unwrap()["context_length"], 350_000);
    let model = json(setup.send(get("/v1/models/slopfarm/recommended-option")).await).await;
    assert_eq!(model["owned_by"], "slopfarm");
}
