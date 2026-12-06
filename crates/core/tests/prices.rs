//! Prices that a provider publishes for its key, OpenLux's: fetched once for many
//! requests, counted for whole and streamed answers, and a target skipped while its
//! price is unknown and a budget counts it; a routing model waits for them.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use http_body_util::BodyExt;
use serde_json::{Value, json};

use common::{Setup, artificial_analysis, benchmark, json, serve, sse, temp_dir};

/// What a request below costs at Codex-Gpt-2, the dearer of the key's two groups that
/// serve gpt-6.1-terra: 123 prompt tokens at 0.5 × 2 USD per million, 3968 cached ones
/// at a twentieth of that, and 8 completion tokens at five times that, times 0.05883.
const COST: f64 = (123.0 + 3968.0 * 0.05 + 8.0 * 5.0) * 0.05883 / 1e6;

/// OpenLux, whose price list fails with 503 if it is `down`: a key of two groups that
/// spent 649 units, and answers that take 4091 prompt tokens, 3968 of them cached, and
/// 8 completion tokens, as "Say hi" did live on 2026-12-06. Counts the fetches of the
/// price list.
fn openlux(down: bool, fetches: Arc<AtomicU32>) -> Router {
    let pricing = move || async move {
        fetches.fetch_add(1, Ordering::Relaxed);
        if down {
            let error = json!({"success": false, "message": "upstream unavailable"});
            return (StatusCode::SERVICE_UNAVAILABLE, axum::Json(error)).into_response();
        }
        axum::Json(json!({"success": true, "data": [
            {"model_name": "gpt-6.1-terra", "quota_type": 0, "model_ratio": 0.5, "completion_ratio": 5,
             "cache_ratio": 0.05, "enable_groups": ["Codex-Gpt-1", "Codex-Gpt-2", "Openai-Gpt-2"]},
            {"model_name": "gpt-4.1-mini", "quota_type": 0, "model_ratio": 0.2, "completion_ratio": 4,
             "enable_groups": ["Azure-Gpt-2"]}
        ], "group_ratio": {"Codex-Gpt-1": 0.03677, "Codex-Gpt-2": 0.05883, "Openai-Gpt-2": 0.7353, "Azure-Gpt-2": 0.1}}))
        .into_response()
    };
    let subscription =
        || async { axum::Json(json!({"object": "billing_subscription", "group": "Codex-Gpt-2,Codex-Gpt-1"})) };
    let token = || async {
        axum::Json(
            json!({"success": true, "message": "", "data": {"name": "slopfarm", "total_granted": 0,
            "total_used": 649, "total_available": -649, "unlimited_quota": true}}),
        )
    };
    let answer = |axum::Json(body): axum::Json<Value>| async move {
        let usage = json!({"prompt_tokens": 4091, "completion_tokens": 8, "total_tokens": 4099,
                           "prompt_tokens_details": {"cached_tokens": 3968}});
        let model = body["model"].clone();
        if body["stream"] == true {
            let chunk = |choices: Value| json!({"id": "up", "object": "chat.completion.chunk", "created": 1, "model": model, "choices": choices});
            let mut last = chunk(json!([]));
            last["usage"] = usage;
            return sse([
                chunk(json!([{"index": 0, "delta": {"content": "hi"}}])),
                chunk(json!([{"index": 0, "delta": {}, "finish_reason": "stop"}])),
                last,
            ]);
        }
        axum::Json(
            json!({"id": "up", "object": "chat.completion", "created": 1, "model": model, "usage": usage,
            "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "hi"}}]}),
        )
        .into_response()
    };
    let models =
        || async { axum::Json(json!({"object": "list", "data": [{"id": "gpt-6.1-terra", "object": "model"}]})) };
    Router::new()
        .route("/v1/models", get(models))
        .route("/api/pricing", get(pricing))
        .route("/v1/dashboard/billing/subscription", get(subscription))
        .route("/api/usage/token/", get(token))
        .route("/v1/chat/completions", post(answer))
}

async fn ask(setup: &Setup<()>, model: &str, stream: bool) -> Response {
    let body = json!({"model": model, "stream": stream, "messages": [{"role": "user", "content": "Say hi"}]});
    let (parts, body) = setup.post(None, &body).await.into_parts();
    // Reading the whole answer finishes the request, which charges its cost.
    let bytes = body.collect().await.unwrap().to_bytes();
    Response::from_parts(parts, Body::from(bytes))
}

#[tokio::test]
async fn openlux_requests_cost_what_its_price_list_says() {
    let (fetches, failures) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let lux = serve(openlux(false, fetches.clone())).await;
    let down = serve(openlux(true, failures.clone())).await;
    let config = format!(
        r#"
        [providers.lux]
        base_url = "{lux}"
        dialect = "openlux"
        [providers.down]
        base_url = "{down}"
        dialect = "openlux"
        [providers.backup]
        base_url = "{lux}"
        [aliases]
        terra = ["lux/gpt-6.1-terra", "backup/x"]
        new = ["lux/gpt-new", "backup/x"]
        fallback = ["down/gpt-6.1-terra", "backup/x"]
        [budgets.upstream]
        "lux/*" = {{ "1d" = 0.00008 }}
        "down/*" = {{ "1d" = 1 }}
        "#
    );
    let setup = Setup::new((), temp_dir(), &config).await;

    // The first request waits for the price list; a suffix that sets OpenLux's
    // priority costs as much, at the dearest group of the key.
    for (model, stream) in [
        ("lux/gpt-6.1-terra", false),
        ("lux/gpt-6.1-terra", true),
        ("lux/gpt-6.1-terra:floor", false),
    ] {
        assert_eq!(ask(&setup, model, stream).await.status(), StatusCode::OK, "{model}");
    }
    // A model the list does not price, or a provider whose list cannot be fetched, is
    // skipped while a budget counts it.
    for (model, why) in [
        ("lux/gpt-new", "the price list of lux has no price for it"),
        ("lux/gpt-4.1-mini", "the price list of lux has no price for it"),
        (
            "down/gpt-6.1-terra",
            "the price list of down could not be fetched: upstream responded 503",
        ),
    ] {
        let refused = ask(&setup, model, false).await;
        assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR, "{model}");
        let message = json(refused).await["error"]["message"].as_str().unwrap().to_owned();
        assert!(message.contains(why), "{message}");
    }
    for model in ["new", "fallback", "terra", "terra"] {
        assert_eq!(ask(&setup, model, false).await.status(), StatusCode::OK, "{model}");
    }
    let refused = ask(&setup, "lux/gpt-6.1-terra", false).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS, "past the budget");
    assert_eq!(
        (fetches.load(Ordering::Relaxed), failures.load(Ordering::Relaxed)),
        (1, 1),
        "fetched once, and not again at once after a failure"
    );

    let prices = setup.prices.status();
    let seen: Vec<_> = (prices.iter())
        .map(|p| {
            (
                p.provider.as_str(),
                p.prices.as_ref().map(|(_, list)| list.len()),
                p.error.is_some(),
            )
        })
        .collect();
    assert_eq!(seen, [("down", None, true), ("lux", Some(1), false)]);
    let limits = setup.limits.status().await;
    let lux = limits.iter().find(|l| l.provider == "lux").unwrap();
    let spent = &lux.quota.as_ref().unwrap().windows[0];
    assert_eq!(
        (spent.name.as_str(), spent.detail.as_deref()),
        ("spent", Some("0.0013 USD"))
    );

    let answered: Vec<_> = (setup.records().await.into_iter())
        .filter(|r| r.status == 200)
        .map(|r| (r.model, r.provider.to_string(), r.cost))
        .collect();
    let lux = |model: &str| (model.to_owned(), "lux".to_owned(), Some(COST));
    let backup = |model: &str| (model.to_owned(), "backup".to_owned(), None);
    let expected = [
        lux("lux/gpt-6.1-terra"),
        lux("lux/gpt-6.1-terra"),
        lux("lux/gpt-6.1-terra:floor"),
        backup("new"),
        backup("fallback"),
        lux("terra"),
        backup("terra"),
    ];
    assert_eq!(answered.len(), expected.len(), "{answered:?}");
    for (answered, expected) in answered.iter().zip(&expected) {
        assert_eq!((&answered.0, &answered.1), (&expected.0, &expected.1));
        let close = answered.2.zip(expected.2).is_none_or(|(a, e)| (a - e).abs() < 1e-12);
        assert!(close && answered.2.is_some() == expected.2.is_some(), "{answered:?}");
    }
}

/// A routing model waits for the price list of a provider it routes to, so that the
/// model counts at its price from the first request on, while a budget counts it.
#[tokio::test]
async fn a_routing_model_waits_for_the_price_list() {
    let fetches = Arc::new(AtomicU32::new(0));
    let lux = serve(openlux(false, fetches.clone())).await;
    let terra = benchmark("GPT-6.1 Terra", "gpt-6-1-terra", 60.0, 1.0, (1.0, 5.0));
    let aa = serve(artificial_analysis(json!([terra]))).await;
    let config = format!(
        r#"
        [artificial_analysis]
        api_key_file = "$DIR/aa.key"
        base_url = "{}/api/v2"
        [providers.lux]
        base_url = "{lux}"
        dialect = "openlux"
        [budgets.upstream]
        "lux/*" = {{ "1d" = 1 }}
        "#,
        aa.trim_end_matches("/v1"),
    );
    let dir = temp_dir();
    std::fs::write(dir.join("aa.key"), "aa-key\n").unwrap();
    let setup = Setup::new((), dir, &config).await;

    let answer = ask(&setup, "slopfarm/recommended-option", false).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert_eq!(json(answer).await["model"], "gpt-6-1-terra");
    assert_eq!(fetches.load(Ordering::Relaxed), 1);
    let recorded = setup.records().await.pop().unwrap();
    assert_eq!(recorded.provider.to_string(), "lux");
    assert!((recorded.cost.unwrap() - COST).abs() < 1e-12, "{:?}", recorded.cost);
}
