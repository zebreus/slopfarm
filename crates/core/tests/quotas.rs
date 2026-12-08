//! What slopfarm learns about upstream targets: the usage limits that providers report,
//! and the targets that failed recently. An alias skips a target that is past either,
//! and the dashboard sees both.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use serde_json::{Value, json};

use common::{Setup, json, serve, sse, temp_dir, text};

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
    assert!(limits[0].error.as_ref().unwrap().contains("invalid key"));
    let window = &limits[1].windows.as_ref().unwrap().1[0];
    assert_eq!(
        (window.name.as_str(), window.detail.as_deref(), window.exhausted),
        ("free models per day", Some("50 of 50 requests"), true)
    );

    assert_eq!(setup.complete("free", false).await.status(), StatusCode::OK);
    assert_eq!(setup.complete("paid", false).await.status(), StatusCode::OK);
    let refused = setup.complete("router/x:free", false).await;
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

/// A provider whose free model is rate-limited for two minutes, whose `gone` model no
/// longer exists and whose `crashing` model fails midway through its answer.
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
            "crashing" => sse([
                json!({"id": "x", "object": "chat.completion.chunk", "created": 1, "model": "crashing",
                "choices": [{"index": 0, "delta": {"content": "and then"}}]}),
                json!({"error": {"message": "the model crashed", "type": "server_error"}}),
            ]),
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
    for model in ["free", "free", "old", "old"] {
        assert_eq!(setup.complete(model, false).await.status(), StatusCode::OK, "{model}");
    }
    assert_eq!(
        setup.complete("mock/dead:free", false).await.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "the last target is tried anyway"
    );
    let streamed = setup.complete("mock/crashing", true).await;
    assert!(text(streamed).await.contains("the model crashed"));

    let cooling: Vec<_> = setup
        .limits
        .cooldowns()
        .into_iter()
        .map(|c| {
            let lasts = c.until.duration_since(std::time::SystemTime::now()).unwrap().as_secs();
            (c.target, c.failures, lasts, c.reason)
        })
        .collect();
    assert_eq!(cooling.len(), 3);
    let (crashing, dead, gone) = (&cooling[0], &cooling[1], &cooling[2]);
    assert_eq!(
        (crashing.0.as_str(), crashing.1, crashing.3.as_str()),
        ("mock/crashing", 1, "502 the model crashed"),
        "a stream that fails midway"
    );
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
    let expected = [
        ("free", 2),
        ("free", 1),
        ("old", 2),
        ("old", 1),
        ("mock/dead:free", 1),
        ("mock/crashing", 1),
    ];
    assert_eq!(
        attempts,
        expected.map(|(m, a)| (m.to_owned(), a)),
        "skipped while cooling down"
    );
}

/// Limits that cannot be read again stay as they were read last.
#[tokio::test]
async fn a_failed_fetch_keeps_the_limits() {
    let reads = Arc::new(AtomicU32::new(0));
    let counted = reads.clone();
    let key = move || {
        let read = counted.fetch_add(1, Ordering::Relaxed);
        async move {
            if read > 0 {
                return (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": "down"})));
            }
            let free = json!({"used": 50, "limit": 50, "remaining": 0});
            let data = json!({"data": {"effective_budget": null, "free_model_daily_requests": free}});
            (StatusCode::OK, axum::Json(data))
        }
    };
    let refuse = || async { (StatusCode::TOO_MANY_REQUESTS, "slow down") };
    let mock = Router::new()
        .route("/v1/key", get(key))
        .route("/v1/chat/completions", post(refuse));
    let base = serve(mock).await;
    let config = format!("[providers.router]\nbase_url = \"{base}\"\ndialect = \"openrouter\"");
    let setup = Setup::new((), temp_dir(), &config).await;
    setup.limits.status().await;
    // The refusal reads the limits again, which fails.
    assert_eq!(
        setup.complete("router/x", false).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let mut limits = setup.limits.status().await;
    while limits[0].error.is_none() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        limits = setup.limits.status().await;
    }
    assert_eq!(reads.load(Ordering::Relaxed), 2);
    assert!(limits[0].windows.as_ref().unwrap().1[0].exhausted);
    let refused = setup.complete("router/x:free", false).await;
    assert_eq!(
        json(refused).await["error"]["code"],
        "quota_exceeded",
        "the free models stay skipped"
    );
}

/// A target that cools down is tried when the targets before it are skipped.
#[tokio::test]
async fn a_cooling_target_is_tried_when_the_others_are_skipped() {
    let (base, router) = (serve(flaky()).await, serve(openrouter(false)).await);
    let config = format!(
        r#"
        [providers.mock]
        base_url = "{base}"
        [providers.router]
        base_url = "{router}"
        dialect = "openrouter"
        [aliases]
        old = ["mock/gone", "router/x:free"]
        "#
    );
    let setup = Setup::new((), temp_dir(), &config).await;
    // The free models are used up, and the gone model cools down after the first request.
    setup.limits.status().await;
    setup.complete("old", false).await;
    let again = setup.complete("old", false).await;
    assert_eq!(again.status(), StatusCode::NOT_FOUND, "the gone model is tried again");
    let attempts: Vec<_> = setup.records().await.iter().map(|r| r.attempts).collect();
    assert_eq!(attempts, [1, 1]);
}

/// An OpenCode Go account with 40% of its 5 hours used, and its week used up if `spent`,
/// with two models that draw on the plan, a free one and an embedding model.
fn go(spent: bool) -> Router {
    let meter = |status: &str, percent: u32| json!({"status": status, "percent": percent, "resetsAt": "2027-01-01T00:00:00.000Z"});
    let week = if spent {
        meter("rate-limited", 100)
    } else {
        meter("ok", 10)
    };
    let usage = json!({"usage": {"rolling": meter("ok", 40), "weekly": week, "monthly": meter("ok", 5)}});
    let model = |id: &str, limit: u32| json!({"id": id, "type": "chat", "go": {"monthly_usage": {"go": limit}}});
    let models = json!({"object": "list", "data": [
        model("kimi-k3", 15), model("glm-5.3", 200),
        {"id": "beam-contributor", "type": "chat"},
        {"id": "text-embedding-3-small", "type": "embedding", "go": {"monthly_usage": {"go": 10}}},
    ]});
    Router::new()
        .route("/inference/go/v1/usage", get(move || async move { axum::Json(usage) }))
        .route(
            "/inference/go/openai/v1/models",
            get(move || async move { axum::Json(models) }),
        )
}

#[tokio::test]
async fn opencode_go_shows_what_each_model_has_left() {
    let account = |name: &str, base: String| {
        let base = base.replace("/v1", "/inference/go/openai/v1");
        format!("[providers.{name}]\nbase_url = \"{base}\"\ndialect = \"opencode\"\n")
    };
    let config = account("go", serve(go(false)).await) + &account("spent", serve(go(true)).await);
    let setup = Setup::new((), temp_dir(), &config).await;
    let limits = setup.limits.status().await;
    let left: Vec<Vec<_>> = (limits.iter())
        .map(|p| {
            (p.models.iter())
                .map(|m| (m.model.as_str(), (m.usd * 100.0).round() / 100.0, m.window.as_str()))
                .collect()
        })
        .collect();
    // 60% of the 5 hours are left, a fifth of the month: 12% of each chat model's monthly
    // limit. Free models have none.
    assert_eq!(left[0], [("glm-5.3", 24.0, "5 hours"), ("kimi-k3", 1.8, "5 hours")]);
    assert_eq!(left[1], [("glm-5.3", 0.0, "week"), ("kimi-k3", 0.0, "week")]);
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
            let (_, windows) = p.windows.as_ref().unwrap();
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

    assert_eq!(setup.complete("uncensored", false).await.status(), StatusCode::OK);
    let refused = setup.complete("full/ablitron-pro", false).await;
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

/// A MiniMax plan a day into its week, with 10% of the week and 20% of its 5 hours used,
/// answers of a million tokens in and 100,000 out, and MiniMax-M3.1-Flash rate-limited.
fn minimax() -> Router {
    let now = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH))
        .unwrap()
        .as_millis() as u64;
    let (hour, day) = (3_600_000, 86_400_000);
    let remains = json!({"model_remains": [{
        "model_name": "general", "start_time": now - hour, "end_time": now + 4 * hour,
        "current_interval_status": 1, "current_interval_remaining_percent": 80,
        "weekly_start_time": now - day, "weekly_end_time": now + 6 * day,
        "current_weekly_status": 1, "current_weekly_remaining_percent": 90
    }], "base_resp": {"status_code": 0, "status_msg": "success"}});
    let answer = |axum::Json(body): axum::Json<Value>| async move {
        if body["model"] == "MiniMax-M3.1-Flash" {
            return (StatusCode::TOO_MANY_REQUESTS, "rate limited").into_response();
        }
        let usage = json!({"prompt_tokens": 1_000_000, "completion_tokens": 100_000, "total_tokens": 1_100_000});
        axum::Json(
            json!({"id": "x", "object": "chat.completion", "created": 1, "model": body["model"],
            "usage": usage, "choices": [{"index": 0, "finish_reason": "stop",
            "message": {"role": "assistant", "content": "ok"}}]}),
        )
        .into_response()
    };
    Router::new()
        .route(
            "/v1/token_plan/remains",
            get(move || async move { axum::Json(remains) }),
        )
        .route("/v1/chat/completions", post(answer))
}

#[tokio::test]
async fn a_minimax_plan_learns_what_its_week_holds() {
    let base = serve(minimax()).await;
    let config = format!("[providers.minimax]\nbase_url = \"{base}\"\ndialect = \"minimax\"\nplan_price = 55");
    let setup = Setup::new((), temp_dir(), &config).await;
    let wait = || tokio::time::sleep(std::time::Duration::from_millis(10));
    // MiniMax-M4's API price, 0.8 + 0.31 USD, at the share of the plan seen live: 0.45.
    assert_eq!(
        setup.complete("minimax/MiniMax-M4", false).await.status(),
        StatusCode::OK
    );
    while setup.store.recent(1).await.unwrap().is_empty() {
        wait().await;
    }
    // A refusal reads the limits again, and slopfarm learns from them.
    let refused = setup.complete("minimax/MiniMax-M3.1-Flash", false).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);

    // The week is 10% used by the 0.4995 USD that slopfarm spent at the known shares: it
    // holds 4.995, 11.1 USD of MiniMax-M4 at API prices and 51.5 of MiniMax-M3.1-Flash. The
    // 5 hours hold nothing that slopfarm spent, so they leave what the week leaves.
    let mut left = Vec::new();
    for _ in 0..200 {
        let limits = setup.limits.status().await;
        left = (limits.iter().flat_map(|p| &p.models))
            .map(|m| (m.model.clone(), (m.usd * 100.0).round() / 100.0, m.window.clone()))
            .collect();
        if !left.is_empty() {
            break;
        }
        wait().await;
    }
    let left: Vec<_> = left.iter().map(|(m, usd, w)| (m.as_str(), *usd, w.as_str())).collect();
    assert_eq!(
        left,
        [("MiniMax-M3.1-Flash", 46.35, "week"), ("MiniMax-M4", 9.99, "week")]
    );

    // A week of the plan is 55 USD times 0.23 of a month: 12.65, over the 4.995 it holds.
    assert_eq!(
        setup.complete("minimax/MiniMax-M4", false).await.status(),
        StatusCode::OK
    );
    let costs: Vec<_> = (setup.records().await.iter())
        .filter(|r| r.status == 200)
        .map(|r| (r.cost.unwrap() * 10_000.0).round() / 10_000.0)
        .collect();
    assert_eq!(costs, [0.4995, 1.2649]);
}
