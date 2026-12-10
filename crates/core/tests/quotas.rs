//! What slopfarm learns about upstream targets: the usage limits that providers report,
//! and the targets that failed recently. An alias skips a target that is past either,
//! and the dashboard sees both. Keys see what is left of their limits and their models'
//! at `/v1/quotas` and in the `RateLimit` headers of answers.

mod common;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};

use common::{Setup, chunk, completion, json, minimax, serve, sse, temp_dir, text};

/// An OpenRouter that lists the models `a` and `x:free`, whose answers cost 0.5 USD, and
/// whose key has its free-model requests for the day used up, or one that refuses the key.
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
    let list = || async { axum::Json(json!({"object": "list", "data": [{"id": "a"}, {"id": "x:free"}]})) };
    let answer = |axum::Json(body): axum::Json<Value>| async move {
        let usage = json!({"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20, "cost": 0.5});
        completion(&body["model"], "ok", usage)
    };
    Router::new()
        .route("/v1/key", get(key))
        .route("/v1/models", get(list))
        .route("/v1/chat/completions", post(answer))
}

/// What a key sees at `/v1/quotas`.
async fn quotas(setup: &Setup<()>, key: Option<&str>) -> Response {
    setup.call(Method::GET, "/v1/quotas", key, Body::empty()).await
}

/// A key sees what is left of its budgets and of its models' at `/v1/quotas`, and of those
/// that a request counts against in the `RateLimit` headers of its answer. A model with
/// one target shows that target's budgets and the limits its provider reports as its own;
/// keys see no other limits of providers, and refusals name none.
#[tokio::test]
async fn keys_see_their_limits_and_those_of_their_models() {
    let router = serve(openrouter(false)).await;
    let config = format!(
        r#"
        [providers.router]
        base_url = "{router}"
        dialect = "openrouter"
        [aliases]
        smart = ["router/a", "router/x:free"]
        free = ["router/x:free"]
        [clients.guest]
        key_file = "$DIR/guest"
        models = ["smart", "free", "router/a"]
        [clients.me]
        key_file = "$DIR/me"
        models = ["smart"]
        internal = true
        expires = 2100-01-01
        [budgets.clients]
        guest = {{ "1h" = 2 }}
        [budgets.downstream]
        smart = {{ "1m" = 1, chars_per_second = 100 }}
        [budgets.upstream]
        "router/a" = {{ "1d" = 5 }}
        "#
    );
    let setup = Setup::new((), temp_dir(), &config).await;
    let (guest, me) = (setup.key("guest"), setup.key("me"));
    assert_eq!(quotas(&setup, None).await.status(), StatusCode::UNAUTHORIZED);

    let budget = |window: &str, seconds: u64, usd: f64| json!({"window": window, "seconds": seconds, "used": 0.0, "used_up": false, "resets_in": seconds, "limit_usd": usd, "left_usd": usd});
    let mut seen = json(quotas(&setup, Some(&guest)).await).await;
    let resets = seen["models"][0]["limits"][0]
        .as_object_mut()
        .unwrap()
        .remove("resets_in");
    assert!(
        (1..=86_400).contains(&resets.unwrap().as_u64().unwrap()),
        "at midnight UTC"
    );
    let mut smart = budget("1m", 60, 1.0);
    smart["chars_per_second"] = json!(100.0);
    let free = json!({"window": "free models per day", "used": 1.0, "used_up": true});
    assert_eq!(
        seen,
        json!({
            "name": "guest",
            "limits": [budget("1h", 3600, 2.0)],
            "models": [
                {"id": "free", "limits": [free]},
                {"id": "router/a", "limits": [budget("1d", 86_400, 5.0)]},
                {"id": "smart", "limits": [smart]},
            ],
        }),
        "smart has two targets, so their limits are not its own"
    );

    let answered = setup.chat(Some(&guest), "smart", false).await;
    assert_eq!(answered.status(), StatusCode::OK);
    assert_eq!(
        answered.headers()["ratelimit-policy"],
        r#""key 1h";q=2000000;qu="usd-micros";w=3600, "model 1m";q=1000000;qu="usd-micros";w=60"#
    );
    let left = answered.headers()["ratelimit"].to_str().unwrap().to_owned();
    let left: Vec<_> = left.split(", ").collect();
    assert!(left[0].starts_with(r#""key 1h";a=1500000;w="#), "{left:?}");
    assert!(left[1].starts_with(r#""model 1m";a=500000;w="#), "{left:?}");

    let refused = setup.chat(Some(&guest), "free", false).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    let message = json(refused).await["error"]["message"].as_str().unwrap().to_owned();
    assert!(
        message.starts_with("the limit `free models per day` of free is used up; it resets in"),
        "{message}"
    );

    let mine = json(quotas(&setup, Some(&me)).await).await;
    assert_eq!(
        (&mine["name"], &mine["expires_at"]),
        (&json!("me"), &json!(4_102_444_800u64))
    );
    assert_eq!(mine["limits"], json!([]));
    let ids: Vec<_> = (mine["models"].as_array().unwrap().iter())
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["internal/router/a", "internal/router/x:free", "smart"]);
    assert_eq!(
        mine["models"][0]["limits"][0]["left_usd"], 4.5,
        "smart's answer counts for its target"
    );
    assert_eq!(mine["models"][1]["limits"][0]["window"], "free models per day");
    assert_eq!(
        mine["models"][2]["limits"][0]["left_usd"], 0.5,
        "smart's budget is shared"
    );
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
                chunk("crashing", json!([{"index": 0, "delta": {"content": "and then"}}])),
                json!({"error": {"message": "the model crashed", "type": "server_error"}}),
            ]),
            model => completion(model, "ok", Value::Null),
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
    // The refusal reads the limits again, which fails.
    assert_eq!(
        setup.complete("router/x", false).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let failed = async {
        loop {
            let limits = setup.limits.status().await;
            if limits[0].error.is_some() {
                return limits;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let limits = tokio::time::timeout(Duration::from_secs(5), failed).await.unwrap();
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
    setup.complete("old", false).await;
    let again = setup.complete("old", false).await;
    assert_eq!(again.status(), StatusCode::NOT_FOUND, "the gone model is tried again");
    let attempts: Vec<_> = setup.records().await.iter().map(|r| r.attempts).collect();
    assert_eq!(attempts, [1, 1]);
}

/// Of targets that all cool down, the one that cools down soonest is tried.
#[tokio::test]
async fn the_target_that_cools_down_soonest_is_tried() {
    let base = serve(flaky()).await;
    let config =
        format!("[providers.mock]\nbase_url = \"{base}\"\n[aliases]\nboth = [\"mock/gone\", \"mock/dead:free\"]");
    let setup = Setup::new((), temp_dir(), &config).await;
    // The gone model cools down for 10 minutes, the free one for 2, as its Retry-After says.
    for _ in 0..2 {
        assert_eq!(
            setup.complete("both", false).await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    let attempts: Vec<_> = setup.records().await.iter().map(|r| r.attempts).collect();
    assert_eq!(attempts, [2, 1]);
}

/// An OpenCode Go account with 40% of its 5 hours used and its week used up if `spent`,
/// and, if `listed`, a model list with two models that draw on the plan, a free one and
/// an embedding model. Each model answers.
fn go(spent: bool, listed: bool) -> Router {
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
        {"id": "beam-contributor", "type": "chat", "cost": {"text": {"input": {"price": 0}, "output": {"price": 0}}}},
        {"id": "text-embedding-3-small", "type": "embedding", "go": {"monthly_usage": {"go": 10}}},
    ]});
    let chat = |axum::Json(body): axum::Json<Value>| async move {
        completion(
            &body["model"],
            "ok",
            json!({"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}),
        )
    };
    let limits = Router::new()
        .route("/inference/go/v1/usage", get(move || async move { axum::Json(usage) }))
        .route("/inference/go/openai/v1/chat/completions", post(chat));
    match listed {
        true => limits.route(
            "/inference/go/openai/v1/models",
            get(move || async move { axum::Json(models) }),
        ),
        false => limits,
    }
}

#[tokio::test]
async fn opencode_go_shows_what_each_model_has_left() {
    let account = |name: &str, base: String| {
        let base = base.replace("/v1", "/inference/go/openai/v1");
        format!("[providers.{name}]\nbase_url = \"{base}\"\ndialect = \"opencode\"\n")
    };
    let config = account("go", serve(go(false, true)).await)
        + &account("spent", serve(go(true, true)).await)
        + &account("unlisted", serve(go(false, false)).await);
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
    // Without the model list, the limits stand; only what each model has left is missing.
    assert!(limits[2].windows.is_some() && left[2].is_empty());

    // Go serves its free models past its limits: those that its list prices at nothing.
    let paid = setup.chat(None, "spent/kimi-k3", false).await;
    assert_eq!(paid.status(), StatusCode::TOO_MANY_REQUESTS);
    let free = setup.chat(None, "spent/beam-contributor", false).await;
    assert_eq!(free.status(), StatusCode::OK);
}

/// An Ablitron plan with shares of its 5 hours and its week used, which reset in an hour
/// and in two days, and answers of a million tokens in, 40% of them cached, and 100,000
/// out.
fn ablitron(used: f64, week: f64) -> Router {
    let now = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH))
        .unwrap()
        .as_secs();
    let window = |used: f64, hours: u64| json!({"used": used, "resets_at": now + hours * 3600});
    let windows = json!({"window": window(used, 1), "week": window(week, 48), "month": window(0.03, 480)});
    let usage = json!({"plan": {"name": "Starter", "windows": windows, "exhausted": null},
        "credit": {"available": true, "left": 0.99}});
    let answer = |axum::Json(body): axum::Json<Value>| async move {
        let usage = json!({"prompt_tokens": 1_000_000, "completion_tokens": 100_000, "total_tokens": 1_100_000,
            "prompt_tokens_details": {"cached_tokens": 400_000}});
        completion(&body["model"], "ok", usage)
    };
    Router::new()
        .route("/v1/usage", get(move || async move { axum::Json(usage) }))
        .route("/v1/chat/completions", post(answer))
}

#[tokio::test]
async fn ablitron_plans_are_skipped_at_a_used_up_window() {
    let (full, room) = (serve(ablitron(1.0, 0.1)).await, serve(ablitron(0.3, 0.1)).await);
    let spent = serve(ablitron(1.0, 1.0)).await;
    let config = format!(
        r#"
        [providers.full]
        base_url = "{full}"
        dialect = "ablitron"
        [providers.abl]
        base_url = "{room}"
        dialect = "ablitron"
        cost_multiplier = {{ estimated = 0.87 }}
        [providers.spent]
        base_url = "{spent}"
        dialect = "ablitron"
        [aliases]
        uncensored = ["full/ablitron-pro", "abl/ablitron-pro"]
        tired = ["full/ablitron-pro", "spent/ablitron-pro"]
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
            ("spent", vec![("5 hours", true), ("week", true), ("month", false)]),
        ]
    );
    assert_eq!(setup.complete("uncensored", false).await.status(), StatusCode::OK);
    // A model answers again once its every used-up window resets, and an alias once one of
    // its targets does.
    let retry = |response: Response| -> u64 {
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        response.headers()[header::RETRY_AFTER]
            .to_str()
            .unwrap()
            .parse()
            .unwrap()
    };
    let wait = retry(setup.complete("full/ablitron-pro", false).await);
    assert!((3500..=3600).contains(&wait), "until the 5 hours reset: {wait}");
    let wait = retry(setup.complete("spent/ablitron-pro", false).await);
    assert!((47 * 3600..=48 * 3600).contains(&wait), "until the week resets: {wait}");
    let wait = retry(setup.complete("tired", false).await);
    assert!((3500..=3600).contains(&wait), "until the 5 hours of full reset: {wait}");

    let records = setup.records().await;
    assert_eq!(records[0].provider.as_ref(), "abl", "the used-up plan is skipped");
    // Ablitron Pro's published price, times the plan's 20 USD for 23 USD of usage.
    let usd = 0.6 * 3.9 + 0.4 * 0.39 + 0.1 * 6.5;
    let cost = records[0].cost.unwrap();
    assert!((cost - usd * 0.87).abs() < 1e-9, "{cost}");
}

/// On a MiniMax plan, requests count at the shares of the plan seen live, and the windows
/// hold what the plan's price says. slopfarm compares the points of the week that its own
/// requests used with those that their share expects; points that requests elsewhere
/// used in between do not count.
#[tokio::test]
async fn a_minimax_plan_compares_the_points_that_its_requests_used() {
    let used = Arc::new(Mutex::new((20, 0)));
    let base = serve(minimax(used.clone())).await;
    let config = format!("[providers.minimax]\nbase_url = \"{base}\"\ndialect = \"minimax\"\nplan_price = 55");
    let setup = Setup::new((), temp_dir(), &config).await;
    let wait = || tokio::time::sleep(Duration::from_millis(20));
    // MiniMax-M4's API price, 0.8 + 0.31 USD, at its share of the plan, 0.45: 0.4995 USD of
    // the plan. A week of the plan is 0.23 of 55 USD, 12.65, so that is 3.949 points.
    for (seen, expected) in [(6.0, 3.949), (12.0, 7.897)] {
        assert_eq!(
            setup.complete("minimax/MiniMax-M4", false).await.status(),
            StatusCode::OK
        );
        let wanted = vec![("week".to_owned(), "MiniMax-M4".to_owned(), seen, expected)];
        assert_eq!(points(&setup, &wanted).await, wanted);
        // Requests elsewhere, between slopfarm's.
        used.lock().unwrap().1 += 3;
    }

    // A refusal reads the limits again: the week is 18% used, and the 5 hours 20%. The week
    // leaves 0.82 of 12.65 USD of the plan, the 5 hours 0.8 of a tenth of that.
    let refused = setup.complete("minimax/MiniMax-M3.1-Flash", false).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    let wanted = [("MiniMax-M3.1-Flash", 10.43, "5 hours"), ("MiniMax-M4", 23.05, "week")]
        .map(|(model, usd, window)| (model.to_owned(), usd, window.to_owned()));
    let mut left = Vec::new();
    for _ in 0..200 {
        let limits = setup.limits.status().await;
        left = (limits.iter().flat_map(|p| &p.models))
            .map(|m| (m.model.clone(), (m.usd * 100.0).round() / 100.0, m.window.clone()))
            .collect();
        if left == wanted {
            break;
        }
        wait().await;
    }
    assert_eq!(left, wanted);
    let costs: Vec<_> = (setup.records().await.iter())
        .filter(|r| r.status == 200)
        .map(|r| (r.cost.unwrap() * 10_000.0).round() / 10_000.0)
        .collect();
    assert_eq!(costs, [0.4995, 0.4995]);
}

/// A request that begins while the points of the one before are being booked counts with
/// it, so that the points of both count. A window counts only for the models it limits:
/// MiniMax-M4 counts toward its week alone.
#[tokio::test]
async fn a_minimax_plan_counts_requests_back_to_back() {
    let used = Arc::new(Mutex::new((0, 0)));
    let base = serve(minimax(used.clone())).await;
    let config = format!("[providers.minimax]\nbase_url = \"{base}\"\ndialect = \"minimax\"\nplan_price = 55");
    let setup = Setup::new((), temp_dir(), &config).await;
    let m4 = || setup.complete("minimax/MiniMax-M4", false);
    // Requests elsewhere use the 5 hours while the first runs.
    let elsewhere = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        used.lock().unwrap().0 += 5;
    };
    let (first, ()) = tokio::join!(m4(), elsewhere);
    assert_eq!(first.status(), StatusCode::OK);
    // The second ends before the points of the first are booked.
    assert_eq!(m4().await.status(), StatusCode::OK);
    let wanted = vec![("week".to_owned(), "MiniMax-M4".to_owned(), 12.0, 7.897)];
    assert_eq!(points(&setup, &wanted).await, wanted);
}

/// The points of the plans' windows, by window and model, seen and expected: once they are
/// `wanted`, or as they are after 4 s.
async fn points(setup: &Setup<()>, wanted: &[(String, String, f64, f64)]) -> Vec<(String, String, f64, f64)> {
    let mut points = Vec::new();
    for _ in 0..200 {
        let limits = setup.limits.status().await;
        points = (limits.into_iter().flat_map(|p| p.points))
            .map(|p| (p.window, p.model, p.seen, (p.expected * 1000.0).round() / 1000.0))
            .collect();
        if points == wanted {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    points
}
