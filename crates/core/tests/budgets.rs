//! Rolling budgets behind the gateway: requests are charged by price, as configured or as
//! the provider's model list says, or by the cost the provider reports, times the
//! provider's multiplier, for the model requested, the target that answered and the
//! client. Past a budget of the model or the client, requests are refused or throttled;
//! past one of a target, aliases try their next target. Also after a restart.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use http_body_util::BodyExt;
use serde_json::{Value, json};

use common::{Setup, answer, chunk, completion, json, retry_after, serve, sse, temp_dir, text};

/// The text of every answer: 50 characters.
const TEXT: &str = "fifty characters of text, which take half a second";

/// A provider whose every answer takes 1000 prompt and 1000 completion tokens, and
/// that reports a cost of 0.75 USD if `reports` is set.
fn provider(reports: bool) -> Router {
    let chat = move |axum::Json(body): axum::Json<Value>| async move {
        let mut usage = json!({"prompt_tokens": 1000, "completion_tokens": 1000, "total_tokens": 2000});
        if reports {
            usage["cost"] = json!(0.75);
        }
        answer(&body, TEXT, usage)
    };
    Router::new().route("/v1/chat/completions", post(chat))
}

async fn config() -> String {
    let (priced, reporting) = (serve(provider(false)).await, serve(provider(true)).await);
    let config = format!(
        r#"
        [providers.mock]
        base_url = "{priced}"
        [providers.unpriced]
        base_url = "{priced}"
        [providers.router]
        base_url = "{reporting}"
        dialect = "openrouter"
        [providers.discounted]
        base_url = "{reporting}"
        dialect = "openrouter"
        cost_multiplier = {{ reported = 0.1 }}
        [providers.plan]
        base_url = "{priced}"
        dialect = "minimax"
        cost_multiplier = {{ estimated = 0.5 }}

        [prices]
        "mock/*" = {{ input = 100, output = 400 }}

        [aliases]
        fallback = ["mock/up", "router/up"]
        careful = ["unpriced/x", "mock/x"]
        onward = ["unpriced/u", "mock/x"]

        [budgets.upstream]
        "mock/up" = {{ "1m" = 0.5 }}
        "unpriced/u" = {{ "1m" = 1 }}

        [budgets.downstream]
        "mock/m" = {{ "1m" = 1, "10m" = 5 }}
        "router/*" = {{ "1h" = 1.0 }}
        "unpriced/m" = {{ "1m" = 1 }}
        careful = {{ "1m" = 1 }}
        "mock/slow" = {{ "1m" = 0.5, chars_per_second = 100 }}
        "mock/sl*" = {{ "1m" = 1.2 }}
        "mock/paced" = {{ "1m" = 0.5, chars_per_second = 100 }}
        "plan/MiniMax-M4" = {{ "1m" = 0.003 }}
        "mock/blocked" = {{ "1m" = 0 }}
        "#
    );
    config
}

/// An answer that reports no cost counts at the price in the provider's model list: on
/// OpenCode Go, at the model's share of the plan.
#[tokio::test]
async fn an_answer_without_a_cost_counts_at_the_price_of_the_model_list() {
    let models = json!({"object": "list", "data": [{"id": "kimi-k3.1-pro", "type": "chat",
        "cost": {"text": {"input": {"price": 2}, "output": {"price": 10}}}, "go": {"monthly_usage": {"go": 60}}}]});
    let chat = |axum::Json(body): axum::Json<Value>| async move {
        answer(
            &body,
            TEXT,
            json!({"prompt_tokens": 1000, "completion_tokens": 1000, "total_tokens": 2000}),
        )
    };
    let base = common::go(Some(models), None, chat).await;
    let config = format!("[providers.go]\nbase_url = \"{base}\"\ndialect = \"opencode\"\n");
    let setup = Setup::new((), temp_dir(), &config).await;
    assert_eq!(
        setup.complete("internal/go/kimi-k3.1-pro", false).await.status(),
        StatusCode::OK
    );
    // 1000 tokens at 2 and 1000 at 10 USD per million, a sixth of that on the plan.
    let cost = setup.records().await[0].cost.unwrap();
    assert!((cost - 0.012 / 6.0).abs() < 1e-12, "{cost}");
}

#[tokio::test]
async fn budgets_refuse_requests_once_used_up() {
    let config = config().await;
    let setup = Setup::new((), temp_dir(), &config).await;

    // 1000 tokens at 100 and 1000 at 400 USD per million: 0.50 USD a request.
    assert_eq!(setup.complete("internal/mock/m", false).await.status(), StatusCode::OK);
    assert_eq!(
        setup.complete("internal/mock/m", true).await.status(),
        StatusCode::OK,
        "streamed requests count too"
    );
    let refused = setup.complete("internal/mock/m", false).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry = retry_after(&refused);
    assert!((1..=60).contains(&retry), "{retry}");
    let body = json(refused).await;
    assert_eq!(body["error"]["code"], "budget_exceeded");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("the budget of internal/mock/m, 1 USD per 1m, is used up"),
        "{message}"
    );
    let blocked = json(setup.complete("internal/mock/blocked", false).await).await;
    assert_eq!(
        blocked["error"]["message"],
        "the budget of internal/mock/blocked, 0 USD per 1m, is used up; it takes requests again in 60 s"
    );
    assert_eq!(
        setup.complete("internal/mock/other", false).await.status(),
        StatusCode::OK,
        "other models have no budget"
    );

    // The router reports 0.75 USD a request, without a price.
    assert_eq!(
        setup.complete("internal/router/a", false).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        setup.complete("internal/router/b", true).await.status(),
        StatusCode::OK,
        "the budget is shared"
    );
    assert_eq!(
        setup.complete("internal/router/c", false).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    // A target that a budget counts, but that has no price, is a mistake in the
    // configuration: requests fail, rather than go to the next target of an alias.
    for model in ["internal/unpriced/m", "internal/unpriced/u", "careful", "onward"] {
        let unpriced = setup.complete(model, false).await;
        assert_eq!(unpriced.status(), StatusCode::INTERNAL_SERVER_ERROR, "{model}");
        let message = json(unpriced).await["error"]["message"].as_str().unwrap().to_owned();
        assert!(message.contains("[prices]"), "{message}");
    }

    // A target past its own budget is skipped: the alias falls back to its next target,
    // and a request for the target itself is refused.
    assert_eq!(setup.complete("fallback", false).await.status(), StatusCode::OK);
    assert_eq!(setup.complete("fallback", true).await.status(), StatusCode::OK);
    let refused = setup.complete("internal/mock/up", false).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    let message = json(refused).await["error"]["message"].as_str().unwrap().to_owned();
    assert!(
        message.contains("internal/mock/up") && message.contains("0.5 USD per 1m"),
        "{message}"
    );

    // MiniMax publishes its prices: 0.80 and 3.10 USD per million tokens, here counted
    // at half, 0.00195 USD a request.
    assert_eq!(
        setup.complete("internal/plan/MiniMax-M4", false).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        setup.complete("internal/plan/MiniMax-M4", true).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        setup.complete("internal/plan/MiniMax-M4", false).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        setup.complete("internal/discounted/x", false).await.status(),
        StatusCode::OK
    );

    // Past a budget that throttles, requests take turns at 100 characters a second,
    // until the budget that refuses runs out while the last one waits.
    assert_eq!(
        setup.complete("internal/mock/slow", false).await.status(),
        StatusCode::OK
    );
    let started = Instant::now();
    let (whole, streamed, last) = tokio::join!(
        setup.complete("internal/mock/slow", false),
        setup.complete("internal/mock/slow", true),
        setup.complete("internal/mock/slow", false)
    );
    let mut statuses = [whole.status(), streamed.status(), last.status()];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::OK, StatusCode::OK, StatusCode::TOO_MANY_REQUESTS]
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(950),
        "two answers of 50 characters, one after the other: {elapsed:?}"
    );

    // A consumer that leaves while its answer waits for the pace still pays for it.
    assert_eq!(
        setup.complete("internal/mock/paced", false).await.status(),
        StatusCode::OK
    );
    let wait = Duration::from_millis(100);
    assert!(
        tokio::time::timeout(wait, setup.complete("internal/mock/paced", false))
            .await
            .is_err(),
        "the answer waits for the pace"
    );
    let body = json!({"model": "internal/mock/paced", "stream": true, "messages": [{"role": "user", "content": "hi"}]});
    let mut streamed = setup.post(None, &body).await.into_body();
    let _ = tokio::time::timeout(wait, async { while streamed.frame().await.is_some() {} }).await;
    drop(streamed);

    // After a restart, the journal still knows what was spent.
    let dir = setup.dir.clone();
    let records = setup.records().await;
    let refused = records
        .iter()
        .find(|r| r.model == "internal/mock/m" && r.status == 429)
        .expect("refusals are journaled");
    assert!(refused.error.as_deref().unwrap().contains("budget"), "{refused:?}");
    assert_eq!(
        (&*refused.provider, refused.attempts),
        ("", 0),
        "refused before any provider"
    );
    let answered: Vec<_> = records
        .iter()
        .filter(|r| r.model == "fallback")
        .map(|r| (&*r.provider, r.attempts))
        .collect();
    assert_eq!(answered, [("mock", 1), ("router", 1)], "skipped, not tried");
    let throttled = records
        .iter()
        .filter(|r| r.model == "internal/mock/slow" && r.throttled)
        .count();
    assert_eq!(throttled, 2, "throttled requests are marked");
    let cost = |model: &str| {
        let record = records.iter().find(|r| r.model == model && r.status == 200).unwrap();
        record.cost.unwrap()
    };
    assert!(
        (cost("internal/plan/MiniMax-M4") - 0.00195).abs() < 1e-12,
        "{}",
        cost("internal/plan/MiniMax-M4")
    );
    assert!(
        (cost("internal/discounted/x") - 0.075).abs() < 1e-12,
        "{}",
        cost("internal/discounted/x")
    );
    let paced: Vec<_> = records
        .iter()
        .filter(|r| r.model == "internal/mock/paced")
        .map(|r| (r.status, r.cost))
        .collect();
    assert_eq!(paced, [(200, Some(0.5)); 3], "charged though the consumers left");
    let setup = Setup::new((), dir, &config).await;
    assert_eq!(
        setup.complete("internal/mock/m", false).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        setup.complete("internal/router/d", false).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        setup.complete("internal/mock/up", false).await.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "a target's spending too"
    );
}

/// In how many seconds a request for the model may try again, if it is refused.
async fn refused(setup: &Setup<()>, model: &str) -> Option<u64> {
    let response = setup.complete(model, false).await;
    match response.status() {
        StatusCode::OK => None,
        StatusCode::TOO_MANY_REQUESTS => Some(retry_after(&response)),
        status => panic!("{model}: {status}"),
    }
}

/// A window that is used up takes requests again once its share is free: `free_again` of
/// it for a downstream budget, also after a restart, and any money for an upstream one.
#[tokio::test]
async fn a_used_up_window_waits_until_its_share_is_free() {
    let base = serve(provider(false)).await;
    let config = format!(
        r#"
        [providers.mock]
        base_url = "{base}"
        [prices]
        "mock/*small" = {{ input = 40, output = 160 }}
        "mock/*large" = {{ input = 170, output = 680 }}
        [budgets]
        free_again = 0.2
        [budgets.downstream]
        "mock/down-*" = {{ "3s" = 1 }}
        [budgets.upstream]
        "mock/up-*" = {{ "3s" = 1 }}
        "#
    );
    let setup = Setup::new((), temp_dir(), &config).await;
    // 0.20 USD for a small request, and 0.85 for a large one 1.5 s later.
    for model in ["internal/mock/down-small", "internal/mock/up-small"] {
        assert_eq!(refused(&setup, model).await, None);
    }
    let small = Instant::now();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    for model in ["internal/mock/down-large", "internal/mock/up-large"] {
        assert_eq!(refused(&setup, model).await, None);
    }
    // 1.05 of 1 USD: the downstream budget is free again once the large request ages
    // out, the upstream one once the small one does, 1.5 s earlier.
    assert_eq!(refused(&setup, "internal/mock/down-small").await, Some(3));
    let up = refused(&setup, "internal/mock/up-small").await;
    assert!(matches!(up, Some(1 | 2)), "{up:?}");

    tokio::time::sleep_until((small + Duration::from_millis(3200)).into()).await;
    assert_eq!(refused(&setup, "internal/mock/up-small").await, None, "0.85 USD");
    assert!(
        refused(&setup, "internal/mock/down-small").await.is_some(),
        "not a fifth free"
    );
    let dir = setup.dir.clone();
    setup.records().await;
    let setup = Setup::new((), dir, &config).await;
    assert!(
        refused(&setup, "internal/mock/down-small").await.is_some(),
        "after a restart"
    );
}

/// Asks a model as a client; the status and the whole answer.
async fn ask(setup: &Setup<()>, client: &str, model: &str) -> (StatusCode, String) {
    let response = setup.chat(Some(&setup.key(client)), model, false).await;
    (response.status(), text(response).await)
}

/// A client's budget counts what its requests are charged, whatever models they request.
/// Past it, the client's requests are refused, also after a restart, and other clients go
/// on. A target whose cost slopfarm cannot tell is refused for the client.
#[tokio::test]
async fn a_client_budget_counts_its_requests() {
    let base = serve(provider(false)).await;
    let config = format!(
        r#"
        [providers.mock]
        base_url = "{base}"
        [providers.unpriced]
        base_url = "{base}"
        [prices]
        "mock/*" = {{ input = 100, output = 400 }}
        "mock/free" = {{ input = 0, output = 0 }}
        [clients.guest]
        key_file = "$DIR/guest"
        internal = true
        [clients.me]
        key_file = "$DIR/me"
        internal = true
        [budgets.clients]
        guest = {{ "1m" = 1 }}
        "#
    );
    let setup = Setup::new((), temp_dir(), &config).await;
    let (status, body) = ask(&setup, "guest", "internal/unpriced/x").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("[prices]"), "{body}");
    assert_eq!(ask(&setup, "me", "internal/unpriced/x").await.0, StatusCode::OK);

    // 0.50 USD a request, and nothing for the free model.
    for model in [
        "internal/mock/free",
        "internal/mock/a",
        "internal/mock/free",
        "internal/mock/b",
    ] {
        assert_eq!(ask(&setup, "guest", model).await.0, StatusCode::OK, "{model}");
    }
    let (status, body) = ask(&setup, "guest", "internal/mock/free").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        body.contains("the budget of the key, 1 USD per 1m, is used up"),
        "{body}"
    );
    assert_eq!(ask(&setup, "me", "internal/mock/c").await.0, StatusCode::OK);

    let dir = setup.dir.clone();
    setup.records().await;
    let setup = Setup::new((), dir, &config).await;
    assert_eq!(
        ask(&setup, "guest", "internal/mock/free").await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(ask(&setup, "me", "internal/mock/free").await.0, StatusCode::OK);
}

/// A request that waited for its turn past a budget that throttles counts against its
/// client's budget again: the request before it may have used that up.
#[tokio::test]
async fn a_client_budget_counts_again_after_a_throttled_wait() {
    let base = serve(provider(false)).await;
    let config = format!(
        r#"
        [providers.mock]
        base_url = "{base}"
        [prices]
        "mock/*" = {{ input = 100, output = 400 }}
        [clients.guest]
        key_file = "$DIR/guest"
        internal = true
        [budgets.downstream]
        "mock/slow" = {{ "1m" = 0.5, chars_per_second = 100 }}
        [budgets.clients]
        guest = {{ "1m" = 1 }}
        "#
    );
    let setup = Setup::new((), temp_dir(), &config).await;
    // 0.50 USD a request: the first uses up the model's budget, so that the next two take
    // turns, and the one that answers uses up the client's.
    assert_eq!(ask(&setup, "guest", "internal/mock/slow").await.0, StatusCode::OK);
    let (first, second) = tokio::join!(
        ask(&setup, "guest", "internal/mock/slow"),
        ask(&setup, "guest", "internal/mock/slow")
    );
    let mut statuses = [first.0, second.0];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::TOO_MANY_REQUESTS]);
}

#[tokio::test]
async fn copies_that_answered_count_for_their_target_when_another_fails() {
    // A provider that lacks several choices answers the first request, for 0.50 USD,
    // and refuses the rest. A backup answers each request for 0.50 USD.
    let calls = Arc::new(AtomicUsize::new(0));
    let chat = move || async move {
        if calls.fetch_add(1, Ordering::SeqCst) > 0 {
            let error = json!({"error": {"message": "saturated", "type": "rate_limit_error"}});
            return (StatusCode::TOO_MANY_REQUESTS, axum::Json(error)).into_response();
        }
        let usage = json!({"prompt_tokens": 1000, "completion_tokens": 1000, "total_tokens": 2000});
        completion("m", TEXT, usage)
    };
    let flaky = serve(Router::new().route("/v1/chat/completions", post(chat))).await;
    let backup = serve(provider(false)).await;
    let config = format!(
        r#"
        [providers.flaky]
        base_url = "{flaky}"
        lacks = ["multiple_choices"]
        [providers.backup]
        base_url = "{backup}"
        [aliases]
        two = ["flaky/m", "backup/m"]
        [prices]
        "flaky/*" = {{ input = 100, output = 400 }}
        "backup/*" = {{ input = 100, output = 400 }}
        [budgets.upstream]
        "flaky/*" = {{ "1m" = 0.5 }}
        "backup/*" = {{ "1m" = 0.6 }}
        "#
    );
    let dir = temp_dir();
    let setup = Setup::new((), dir.clone(), &config).await;
    let request = |model: &str| json!({"model": model, "n": 2, "messages": [{"role": "user", "content": "hi"}]});
    assert_eq!(setup.post(None, &request("two")).await.status(), StatusCode::OK);
    let refused = json(setup.post(None, &request("internal/flaky/m")).await).await;
    assert_eq!(refused["error"]["code"], "budget_exceeded", "{refused}");
    let costs: Vec<_> = setup.records().await.iter().map(|r| r.cost).collect();
    assert_eq!(costs, [Some(1.0), None], "the copy that answered, and the backup");

    // After a restart, each target still counts only what its own answers cost.
    let setup = Setup::new((), dir, &config).await;
    let refused = json(setup.post(None, &request("internal/flaky/m")).await).await;
    assert_eq!(refused["error"]["code"], "budget_exceeded", "{refused}");
    assert_eq!(
        setup.post(None, &request("internal/backup/m")).await.status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn streamed_copies_that_finished_count_when_another_fails() {
    // Of each request's two copies, one streams its answer for 0.50 USD, and the other
    // begins its answer, then fails once that one has finished.
    let calls = Arc::new(AtomicUsize::new(0));
    let answer = move || async move {
        if calls.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
            let mut answer = chunk(
                "m",
                json!([{"index": 0, "delta": {"content": TEXT}, "finish_reason": "stop"}]),
            );
            answer["usage"] = json!({"prompt_tokens": 1000, "completion_tokens": 1000, "total_tokens": 2000});
            return sse([answer]);
        }
        let start = chunk(
            "m",
            json!([{"index": 0, "delta": {"role": "assistant", "content": "Hi"}}]),
        );
        let error = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            Ok("data: {\"error\": {\"message\": \"overloaded\"}}\n\n".into())
        };
        common::stream_of(start, futures_util::stream::once(error))
    };
    let base = serve(Router::new().route("/v1/chat/completions", post(answer))).await;
    // The second provider streams also when the consumer does not.
    let config = format!(
        r#"
        [providers.streaming]
        base_url = "{base}"
        lacks = ["multiple_choices"]
        [providers.assembled]
        base_url = "{base}"
        lacks = ["multiple_choices", "whole_answers"]
        [prices]
        "streaming/*" = {{ input = 100, output = 400 }}
        "assembled/*" = {{ input = 100, output = 400 }}
        "#
    );
    let setup = Setup::new((), temp_dir(), &config).await;
    for (model, stream) in [("internal/streaming/m", true), ("internal/assembled/m", false)] {
        let request =
            json!({"model": model, "n": 2, "stream": stream, "messages": [{"role": "user", "content": "hi"}]});
        let body = text(setup.post(None, &request).await).await;
        assert!(body.contains("overloaded"), "{body}");
    }
    let costs: Vec<_> = setup.records().await.iter().map(|r| r.cost).collect();
    assert_eq!(costs, [Some(0.5), Some(0.5)], "the copy that finished");
}
