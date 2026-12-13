//! Web search for every model, with providers that search in front of mock search APIs:
//! what reaches the search provider and the model, the order of the providers, falling
//! back, and their credits as the dashboard shows them, also those that slopfarm counts.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use serde_json::{Value, json};

use common::{Seen, Setup, artificial_analysis, completion, json, retry_after, secrets, serve, temp_dir};
use slopfarm_core::Limits;

/// A model that answers `ok`, and notes what it got.
fn model(seen: Seen) -> Router {
    let answer = move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
        seen.push(headers, body.clone());
        completion(
            &body["model"],
            "ok",
            json!({"prompt_tokens": 9, "completion_tokens": 1, "total_tokens": 10}),
        )
    };
    Router::new().route("/v1/chat/completions", post(answer))
}

/// Firecrawl with `left` of 1,000 credits until its billing period ends in `days`, which
/// finds one page, or fails with `status`.
fn firecrawl(seen: Seen, left: u32, days: u64, status: StatusCode) -> Router {
    let now = SystemTime::now();
    let end = chrono::DateTime::<chrono::Utc>::from(now + Duration::from_secs(days * 86_400)).to_rfc3339();
    let start = chrono::DateTime::<chrono::Utc>::from(now - Duration::from_secs(86_400)).to_rfc3339();
    let usage = json!({"success": true, "data": {"remainingCredits": left, "planCredits": 1000,
        "billingPeriodStart": start, "billingPeriodEnd": end}});
    let search = move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
        seen.push(headers, body);
        let found = json!({"success": true, "creditsUsed": 2, "data": {"web": [
            {"title": "Announcing Rust 1.100.1", "url": "https://blog.rust-lang.org/releases/latest/", "position": 1,
             "description": "The Rust team has published a new point release of Rust, 1.100.1."}]}});
        match status {
            StatusCode::OK => axum::Json(found).into_response(),
            status => (status, axum::Json(json!({"success": false, "error": "down"}))).into_response(),
        }
    };
    Router::new()
        .route("/v1/search", post(search))
        .route("/v1/team/credit-usage", get(move || async move { axum::Json(usage) }))
}

/// Exa, which finds one page and says that the search cost `cost` USD.
fn exa(cost: f64) -> Router {
    let found = json!({"requestId": "r", "costDollars": {"total": cost}, "results": [
        {"title": "Announcing Rust 1.100.1", "url": "https://blog.rust-lang.org/a", "highlights": ["A point release"]}]});
    Router::new().route("/v1/search", post(move || async move { axum::Json(found) }))
}

/// A configuration with the model at `model` and Firecrawl at each base URL, by name.
fn config(model: &str, searchers: &[(&str, &str)]) -> String {
    let mut config = format!("[providers.full]\nbase_url = \"{model}\"\n");
    for (name, base) in searchers {
        config += &format!("[providers.{name}]\nbase_url = \"{base}\"\ndialect = \"firecrawl\"\n");
    }
    config
}

/// Firecrawl that takes only the key in `key`, and finds nothing; the keys it got.
async fn firecrawl_with_key(key: Arc<Mutex<&'static str>>) -> (String, Seen) {
    let sent = Seen::default();
    let search = {
        let sent = sent.clone();
        move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
            let taken = headers[header::AUTHORIZATION] == format!("Bearer {}", key.lock().unwrap());
            sent.push(headers, body);
            match taken {
                true => axum::Json(json!({"success": true, "data": {"web": []}})).into_response(),
                false => (
                    StatusCode::UNAUTHORIZED,
                    axum::Json(json!({"success": false, "error": "bad key"})),
                )
                    .into_response(),
            }
        }
    };
    (serve(Router::new().route("/v1/search", post(search))).await, sent)
}

fn asking(content: &str, options: Value) -> Value {
    json!({"model": "internal/full/m", "messages": [{"role": "user", "content": content}], "web_search_options": options})
}

#[tokio::test]
async fn a_model_gets_what_a_search_found_with_the_question() {
    let (llm, found) = (Seen::default(), Seen::default());
    let (model, fc) = (
        serve(model(llm.clone())).await,
        serve(firecrawl(found.clone(), 900, 20, StatusCode::OK)).await,
    );
    let setup = Setup::new((), temp_dir(), &config(&model, &[("fc", &fc)])).await;

    let response = setup
        .post(
            None,
            &asking("What is the  latest\nRust?", json!({"search_context_size": "low"})),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let (_, search) = found.last();
    assert_eq!(search["query"], "What is the latest Rust?", "on one line");
    assert_eq!(search["limit"], 3, "low context");
    let (_, sent) = llm.last();
    assert!(sent.get("web_search_options").is_none(), "slopfarm searched instead");
    let content = sent["messages"][0]["content"].as_str().unwrap();
    assert!(
        content.starts_with("What is the  latest\nRust?\n\nResults of a web search"),
        "{content}"
    );
    assert!(
        content.contains("1. Announcing Rust 1.100.1\nhttps://blog.rust-lang.org/releases/latest/\n"),
        "{content}"
    );

    // A conversation that ends with a tool's answer gets the results after it.
    let body = json!({"model": "internal/full/m", "web_search_options": {}, "messages": [
        {"role": "user", "content": "Look it up"},
        {"role": "assistant", "tool_calls": [{"id": "c", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "c", "content": "nothing"}]});
    assert_eq!(setup.post(None, &body).await.status(), StatusCode::OK);
    let (_, sent) = llm.last();
    let messages = sent["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[3]["role"], "user");
    assert_eq!(found.last().1["limit"], 5, "medium context by default");
}

#[tokio::test]
async fn secrets_never_reach_a_search_provider() {
    let (llm, found) = (Seen::default(), Seen::default());
    let (model, fc) = (
        serve(model(llm.clone())).await,
        serve(firecrawl(found.clone(), 900, 20, StatusCode::OK)).await,
    );
    let setup = Setup::new((), temp_dir(), &config(&model, &[("fc", &fc)])).await;
    let secret = &secrets()[1];
    let response = setup
        .post(None, &asking(&format!("Why does {secret} fail?"), json!({})))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let query = found.last().1["query"].as_str().unwrap().to_owned();
    assert!(
        !query.contains(secret.as_str()) && query.starts_with("Why does "),
        "{query}"
    );
}

#[tokio::test]
async fn searches_spread_over_the_providers_in_a_random_order_and_fall_back() {
    let (one, two, down, spent) = (Seen::default(), Seen::default(), Seen::default(), Seen::default());
    let model = serve(model(Seen::default())).await;
    let first = serve(firecrawl(one.clone(), 900, 20, StatusCode::OK)).await;
    let second = serve(firecrawl(two.clone(), 100, 20, StatusCode::OK)).await;
    let failing = serve(firecrawl(down.clone(), 900, 2, StatusCode::INTERNAL_SERVER_ERROR)).await;
    let used_up = serve(firecrawl(spent.clone(), 0, 1, StatusCode::OK)).await;
    let searchers = [
        ("one", first.as_str()),
        ("two", second.as_str()),
        ("down", failing.as_str()),
        ("spent", used_up.as_str()),
    ];
    let setup = Setup::new((), temp_dir(), &config(&model, &searchers)).await;

    // The provider that fails comes before the other two in a third of the searches. It
    // then cools down, so it is tried once, unless no search of 60 puts it first: less
    // often than once in ten billion runs.
    for _ in 0..60 {
        let response = setup.post(None, &asking("What is new in Rust?", json!({}))).await;
        assert_eq!(response.status(), StatusCode::OK, "another provider searched");
    }
    let count = |seen: &Seen| seen.0.lock().unwrap().len();
    assert_eq!(count(&spent), 0, "used up, so left out");
    assert_eq!(count(&down), 1, "tried once, then cooling down");
    let cooling: Vec<_> = setup.limits.cooldowns().into_iter().map(|c| c.target).collect();
    assert_eq!(cooling, ["down/search"]);
    // A fixed order would give every search to one of them.
    let (one, two) = (count(&one), count(&two));
    assert!(one + two == 60 && one > 0 && two > 0, "{one} and {two}");

    // The dashboard shows each provider's credits of the month.
    let limits = setup.limits.status().await;
    let two = limits.iter().find(|p| p.provider == "two").unwrap();
    let (_, windows) = two.windows.as_ref().unwrap();
    assert_eq!(windows[0].name, "month");
    assert_eq!(windows[0].detail.as_deref(), Some("900 of 1000 credits"));
}

#[tokio::test]
async fn without_a_provider_that_can_search_the_request_fails_with_when_to_try_again() {
    let (llm, spent) = (Seen::default(), Seen::default());
    let model = serve(model(llm.clone())).await;
    let used_up = serve(firecrawl(spent.clone(), 0, 1, StatusCode::OK)).await;
    let setup = Setup::new((), temp_dir(), &config(&model, &[("spent", &used_up)])).await;
    let response = setup.post(None, &asking("What is new?", json!({}))).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let wait = retry_after(&response);
    assert!((86_000..=86_400).contains(&wait), "until the credits reset: {wait}");
    let body = json(response).await;
    assert_eq!(body["error"]["code"], "web_search_unavailable");
    assert_eq!(llm.0.lock().unwrap().len(), 0, "no model answers without the search");

    // A provider that fails cools down for 10 minutes. As the one that cools down soonest,
    // it is still tried, and cools down twice as long when it fails again.
    let tried = Seen::default();
    let failing = serve(firecrawl(tried.clone(), 900, 20, StatusCode::INTERNAL_SERVER_ERROR)).await;
    let setup = Setup::new((), temp_dir(), &config(&model, &[("failing", &failing)])).await;
    for wait in [590..=600, 1190..=1200] {
        let response = setup.post(None, &asking("What is new?", json!({}))).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let after = retry_after(&response);
        assert!(wait.contains(&after), "{after}");
    }
    assert_eq!(tried.0.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn providers_that_only_search_list_no_models() {
    let (llm, found) = (Seen::default(), Seen::default());
    // A model list that slopfarm never asks a provider that only searches for.
    let listed = || async { axum::Json(json!({"object": "list", "data": [{"id": "m", "object": "model"}]})) };
    let (model, fc) = (
        serve(model(llm.clone())).await,
        serve(firecrawl(found, 900, 20, StatusCode::OK).route("/v1/models", get(listed))).await,
    );
    // Nor do the routing models route to it, which it names by default; here no other
    // provider names them.
    let (dir, aa) = artificial_analysis(json!([])).await;
    let config = config(&model, &[("fc", &fc)]).replacen('\n', "\nrouting_models = []\n", 1);
    let setup = Setup::new((), dir, &format!("{aa}{config}")).await;
    let ids = setup.model_ids(None).await;
    assert!(
        ids.iter()
            .all(|id| !id.starts_with("internal/fc/") && !id.starts_with("slopfarm/")),
        "{ids:?}"
    );
}

/// What Exa's window of the month holds, as the dashboard shows it.
async fn exa_month(limits: &Limits) -> (f64, Option<String>) {
    let all = limits.status().await;
    let exa = all.into_iter().find(|p| p.provider == "exa").unwrap();
    let window = exa.windows.unwrap().1.remove(0);
    assert_eq!((window.name.as_str(), window.exhausted), ("month", false));
    (window.used, window.detail)
}

/// Exa reports what each search costs but not what is left of its credit of the month, so
/// slopfarm counts what its searches cost, also after a restart.
#[tokio::test]
async fn slopfarm_counts_what_searches_with_exa_cost_this_month() {
    let (model, exa) = (serve(model(Seen::default())).await, serve(exa(0.25)).await);
    let config =
        format!("[providers.full]\nbase_url = \"{model}\"\n[providers.exa]\nbase_url = \"{exa}\"\ndialect = \"exa\"\n");
    let dir = temp_dir();
    let setup = Setup::new((), dir.clone(), &config).await;
    assert_eq!(exa_month(&setup.limits).await, (0.0, Some("0.00 of 10.00 USD".into())));
    for _ in 0..2 {
        let response = setup.post(None, &asking("What is new in Rust?", json!({}))).await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let spent = (0.05, Some("0.50 of 10.00 USD".into()));
    assert_eq!(exa_month(&setup.limits).await, spent);
    let records = setup.records().await;
    let searched: Vec<_> = (records.iter())
        .map(|r| (r.search_provider.as_deref(), r.search_cost))
        .collect();
    assert_eq!(searched, [(Some("exa"), Some(0.25)); 2]);

    let again = Setup::new((), dir, &config).await;
    assert_eq!(exa_month(&again.limits).await, spent, "as the journal holds it");
}

/// A provider that rejects a key that its key file no longer holds searches with the new
/// one at once, as for models.
#[tokio::test]
async fn a_rotated_search_key_is_read_again_at_once() {
    let model = serve(model(Seen::default())).await;
    let key = Arc::new(Mutex::new("k1"));
    let (searcher, sent) = firecrawl_with_key(key.clone()).await;
    let dir = temp_dir();
    std::fs::write(dir.join("search.key"), "k1").unwrap();
    let config = config(&model, &[("fc", &searcher)]) + "api_key_file = \"$DIR/search.key\"\n";
    let setup = Setup::new((), dir, &config).await;
    let question = asking("What is new?", json!({}));
    let search = || setup.post(None, &question);
    assert_eq!(search().await.status(), StatusCode::OK);

    // Firecrawl now takes only k2, which the key file has; slopfarm has not looked yet.
    *key.lock().unwrap() = "k2";
    std::fs::write(setup.dir.join("search.key"), "k2").unwrap();
    assert_eq!(search().await.status(), StatusCode::OK);
    let keys: Vec<_> = (sent.0.lock().unwrap().iter())
        .map(|(headers, _)| headers[header::AUTHORIZATION].clone())
        .collect();
    assert_eq!(keys, ["Bearer k1", "Bearer k1", "Bearer k2"]);
}
