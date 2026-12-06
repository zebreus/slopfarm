//! What slopfarm learns about upstream targets: the usage limits that providers report,
//! and the targets that failed recently. An alias skips a target that is past either,
//! and the dashboard sees both.

mod common;

use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use serde_json::{Value, json};

use common::{Setup, json, serve, temp_dir};

/// An OpenRouter whose key has its free-model requests for the day used up, or one
/// that refuses the key.
fn openrouter(refuses: bool) -> Router {
    let key = move || async move {
        if refuses {
            let error = json!({"error": {"message": "invalid key", "code": 401}});
            return (StatusCode::UNAUTHORIZED, axum::Json(error));
        }
        let free = json!({"used": 50, "limit": 50, "remaining": 0});
        (
            StatusCode::OK,
            axum::Json(json!({"data": {"effective_budget": null, "free_model_daily_requests": free}})),
        )
    };
    let answer = |axum::Json(body): axum::Json<Value>| async move {
        axum::Json(
            json!({"id": "x", "object": "chat.completion", "created": 1, "model": body["model"],
            "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "ok"}}]}),
        )
    };
    Router::new()
        .route("/v1/key", get(key))
        .route("/v1/chat/completions", post(answer))
}

#[tokio::test]
async fn used_up_limits_skip_their_targets() {
    let (router, refusing) = (serve(openrouter(false)).await, serve(openrouter(true)).await);
    let config = format!(
        r#"
        [providers.router]
        base_url = "{router}"
        dialect = "openrouter"
        [providers.refusing]
        base_url = "{refusing}"
        dialect = "openrouter"
        [providers.backup]
        base_url = "{router}"
        [aliases]
        free = ["router/x:free", "backup/x"]
        paid = ["router/x", "backup/x"]
        "#
    );
    let setup = Setup::new((), temp_dir(), &config).await;

    let limits = setup.limits.status().await;
    let seen: Vec<_> = limits.iter().map(|p| p.provider.as_str()).collect();
    assert_eq!(seen, ["refusing", "router"], "backup reports no limits");
    assert!(limits[0].quota.as_ref().unwrap_err().contains("invalid key"));
    let window = &limits[1].quota.as_ref().unwrap().windows[0];
    assert_eq!(
        (window.name.as_str(), window.detail.as_deref(), window.exhausted),
        ("free models per day", Some("50 of 50 requests"), true)
    );

    let ask = |model: &str| json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
    assert_eq!(setup.post(None, &ask("free")).await.status(), StatusCode::OK);
    assert_eq!(setup.post(None, &ask("paid")).await.status(), StatusCode::OK);
    let refused = setup.post(None, &ask("router/x:free")).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry: u64 = refused.headers()[header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=86_400).contains(&retry), "until midnight UTC: {retry}");
    let error = json(refused).await;
    assert_eq!(error["error"]["code"], "quota_exceeded");

    let answered: Vec<_> = setup
        .records()
        .await
        .into_iter()
        .map(|r| (r.model, r.provider.to_string()))
        .collect();
    assert_eq!(
        answered[..2],
        [("free".into(), "backup".into()), ("paid".into(), "router".into())],
        "free models skip to the next target, paid ones do not"
    );
}

/// A provider whose free model is rate-limited for two minutes and whose `gone` model no
/// longer exists.
fn flaky() -> Router {
    let answer = |axum::Json(body): axum::Json<Value>| async move {
        let error = |status: StatusCode, message: &str| {
            let body = json!({"error": {"message": message, "code": status.as_u16()}});
            (status, axum::Json(body)).into_response()
        };
        match body["model"].as_str().unwrap() {
            "dead:free" => {
                let mut response = error(StatusCode::TOO_MANY_REQUESTS, "Provider returned error");
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, "120".parse().unwrap());
                response
            }
            "gone" => error(StatusCode::NOT_FOUND, "no such model"),
            model => axum::Json(
                json!({"id": "x", "object": "chat.completion", "created": 1, "model": model,
                "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "ok"}}]}),
            )
            .into_response(),
        }
    };
    Router::new().route("/v1/chat/completions", post(answer))
}

#[tokio::test]
async fn failing_targets_cool_down() {
    let base = serve(flaky()).await;
    let config = format!(
        r#"
        [providers.mock]
        base_url = "{base}"
        [aliases]
        free = ["mock/dead:free", "mock/ok"]
        old = ["mock/gone", "mock/ok"]
        "#
    );
    let setup = Setup::new((), temp_dir(), &config).await;
    let ask = |model: &str| json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
    for model in ["free", "free", "old", "old"] {
        assert_eq!(setup.post(None, &ask(model)).await.status(), StatusCode::OK, "{model}");
    }
    assert_eq!(
        setup.post(None, &ask("mock/dead:free")).await.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "the last target is tried anyway"
    );

    let cooling: Vec<_> = setup
        .limits
        .cooldowns()
        .into_iter()
        .map(|c| {
            let lasts = c.until.duration_since(std::time::SystemTime::now()).unwrap().as_secs();
            (c.target, c.failures, lasts, c.reason)
        })
        .collect();
    assert_eq!(cooling.len(), 2);
    let (dead, gone) = (&cooling[0], &cooling[1]);
    assert_eq!(
        (dead.0.as_str(), dead.1, dead.3.as_str()),
        ("mock/dead:free", 2, "429 Provider returned error")
    );
    assert!((100..=120).contains(&dead.2), "as Retry-After says: {}", dead.2);
    assert_eq!((gone.0.as_str(), gone.1), ("mock/gone", 1));
    assert!(
        (580..=600).contains(&gone.2),
        "10 minutes without Retry-After: {}",
        gone.2
    );

    let attempts: Vec<_> = setup
        .records()
        .await
        .into_iter()
        .map(|r| (r.model, r.attempts))
        .collect();
    let expected = [("free", 2), ("free", 1), ("old", 2), ("old", 1), ("mock/dead:free", 1)];
    assert_eq!(
        attempts,
        expected.map(|(m, a)| (m.to_owned(), a)),
        "skipped while cooling down"
    );
}

/// An OpenCode Go account with 40% of its 5 hours used, and two models.
fn go() -> Router {
    let meter = |percent: u32| json!({"status": "ok", "percent": percent, "resetsAt": "2027-01-01T00:00:00.000Z"});
    let usage = json!({"usage": {"rolling": meter(40), "weekly": meter(10), "monthly": meter(5)}});
    let model = |id: &str, limit: u32| json!({"id": id, "type": "chat", "go": {"monthly_usage": {"go": limit}}});
    let models = json!({"object": "list", "data": [model("kimi-k3", 15), model("glm-5.3", 200)]});
    Router::new()
        .route("/inference/go/v1/usage", get(move || async move { axum::Json(usage) }))
        .route(
            "/inference/go/v1/models",
            get(move || async move { axum::Json(models) }),
        )
}

#[tokio::test]
async fn opencode_go_shows_what_each_model_has_left() {
    let base = serve(go()).await.replace("/v1", "/inference/go/openai/v1");
    let config = format!("[providers.go]\nbase_url = \"{base}\"\ndialect = \"opencode\"");
    let setup = Setup::new((), temp_dir(), &config).await;
    let limits = setup.limits.status().await;
    let quota = limits[0].quota.as_ref().unwrap();
    let left: Vec<_> = (quota.models.iter())
        .map(|m| (m.model.as_str(), (m.usd * 100.0).round() / 100.0, m.window.as_str()))
        .collect();
    // 60% of the 5 hours are left, a fifth of the month: 12% of each model's monthly limit.
    assert_eq!(left, [("glm-5.3", 24.0, "5 hours"), ("kimi-k3", 1.8, "5 hours")]);
}

/// An Ablitron plan with a share of its 5 hours used, which resets in an hour, and answers
/// of a million tokens in, 40% of them cached, and 100,000 out.
fn ablitron(used: f64) -> Router {
    let resets = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH))
        .unwrap()
        .as_secs()
        + 3600;
    let window = |used: f64| json!({"used": used, "resets_at": resets});
    let windows = json!({"window": window(used), "week": window(0.1), "month": window(0.03)});
    let usage = json!({"plan": {"name": "Starter", "windows": windows, "exhausted": null},
        "credit": {"available": true, "left": 0.99}});
    let answer = |axum::Json(body): axum::Json<Value>| async move {
        let usage = json!({"prompt_tokens": 1_000_000, "completion_tokens": 100_000, "total_tokens": 1_100_000,
            "prompt_tokens_details": {"cached_tokens": 400_000}});
        axum::Json(
            json!({"id": "x", "object": "chat.completion", "created": 1, "model": body["model"], "usage": usage,
            "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "ok"}}]}),
        )
    };
    Router::new()
        .route("/v1/usage", get(move || async move { axum::Json(usage) }))
        .route("/v1/chat/completions", post(answer))
}

#[tokio::test]
async fn ablitron_plans_are_skipped_at_a_used_up_window() {
    let (full, room) = (serve(ablitron(1.0)).await, serve(ablitron(0.3)).await);
    let config = format!(
        r#"
        [providers.full]
        base_url = "{full}"
        dialect = "ablitron"
        [providers.abl]
        base_url = "{room}"
        dialect = "ablitron"
        cost_multiplier = {{ estimated = 0.87 }}
        [aliases]
        uncensored = ["full/ablitron-pro", "abl/ablitron-pro"]
        "#
    );
    let setup = Setup::new((), temp_dir(), &config).await;
    let limits = setup.limits.status().await;
    let seen: Vec<_> = (limits.iter())
        .map(|p| {
            let windows = &p.quota.as_ref().unwrap().windows;
            let windows: Vec<_> = windows.iter().map(|w| (w.name.as_str(), w.exhausted)).collect();
            (p.provider.as_str(), windows)
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("abl", vec![("5 hours", false), ("week", false), ("month", false)]),
            ("full", vec![("5 hours", true), ("week", false), ("month", false)]),
        ]
    );

    let ask = |model: &str| json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
    assert_eq!(setup.post(None, &ask("uncensored")).await.status(), StatusCode::OK);
    let refused = setup.post(None, &ask("full/ablitron-pro")).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry: u64 = refused.headers()[header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((3500..=3600).contains(&retry), "until the 5 hours reset: {retry}");

    let records = setup.records().await;
    assert_eq!(records[0].provider.as_ref(), "abl", "the used-up plan is skipped");
    // Ablitron Pro's published price, times the plan's 20 USD for 23 USD of usage.
    let usd = 0.6 * 3.9 + 0.4 * 0.39 + 0.1 * 6.5;
    let cost = records[0].cost.unwrap();
    assert!((cost - usd * 0.87).abs() < 1e-9, "{cost}");
}
