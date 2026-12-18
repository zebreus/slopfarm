//! The routing model `slopfarm/recommended-option`, against a mock Artificial Analysis,
//! two mock OpenCode Go accounts, a mock OpenRouter and mock providers of the plain dialect.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use slopfarm_core::{Attempt, Role, Route};

use common::{
    Setup, age_model_lists, artificial_analysis, benchmark, chunks, eventually, json, own_tokens, serve, serve_images,
    text,
};

/// The request bodies that the providers got, with the provider's name.
type Seen = Arc<Mutex<Vec<(&'static str, Value)>>>;

const RECOMMENDED: &str = "slopfarm/recommended-option";
/// The recommended option on a budget of 100 USD a day.
const BUDGET: &str = "[budgets.downstream]\n\"slopfarm/recommended-option\" = { \"1d\" = 100 }";

fn benchmarks() -> Value {
    json!([
        benchmark("Kimi K3.1 Pro (Max)", "kimi-k3-1-pro", 47.0, 3.68, (2.0, 10.0)),
        benchmark("Kimi K3.1 Pro (High)", "kimi-k3-1-pro-high", 45.0, 3.0, (2.0, 10.0)),
        benchmark("MiniMax-M4", "minimax-m4", 47.0, 1.74, (0.8, 3.1)),
        benchmark("Free One (Low)", "free-one-low", 44.0, 2.0, (1.0, 1.0)),
        benchmark("Small Model", "small-model", 28.0, 0.1, (0.1, 0.1)),
    ])
}

/// The benchmarks without MiniMax-M4, so that Kimi is the only model on Go's plan that
/// scores, and picks are certain.
fn kimi_only() -> Value {
    let mut benchmarks = benchmarks();
    (benchmarks.as_array_mut().unwrap()).retain(|b| b["slug"] != "minimax-m4");
    benchmarks
}

/// The answer of a provider, streamed if asked for, with 1,000 tokens in and 100 out and
/// the provider's own fields in the usage.
fn answer(body: &Value, reported: Value) -> Response {
    let mut usage = json!({"prompt_tokens": 1000, "completion_tokens": 100, "total_tokens": 1100});
    usage
        .as_object_mut()
        .unwrap()
        .extend(reported.as_object().unwrap().clone());
    common::answer(body, "ok", usage)
}

/// An OpenCode Go account, with its 5 hours used up if `used_up`, its week half used and
/// `month` percent of its month: the base URL that it serves. Its windows reset in 2099,
/// so none of their time has passed. Its Kimi takes text only.
async fn go(name: &'static str, used_up: bool, month: u32, seen: Seen) -> String {
    let models = json!({"object": "list", "data": [
        {"id": "kimi-k3.1-pro", "object": "model", "type": "chat", "limit": {"context": 1_048_576},
         "modalities": {"input": ["text"], "output": ["text"]},
         "cost": {"text": {"input": {"price": 2}, "output": {"price": 10}}},
         "capabilities": {"reasoning": {"effort": ["low", "high", "max"], "default": {"type": "effort", "value": "max"}}},
         "go": {"monthly_usage": {"go": 60}}},
        {"id": "minimax-m4", "object": "model", "type": "chat", "limit": {"context": 1_000_000},
         "cost": {"text": {"input": {"price": 0.8}, "output": {"price": 3.1}}},
         "go": {"monthly_usage": {"go": 15}}},
        {"id": "small-model", "object": "model", "type": "chat", "limit": {"context": 400_000},
         "go": {"monthly_usage": {"go": 600}}},
    ]});
    let meter =
        |status: &str, percent| json!({"status": status, "percent": percent, "resetsAt": "2099-01-01T00:00:00.000Z"});
    let usage = json!({"usage": {
        "rolling": meter(if used_up { "rate-limited" } else { "ok" }, 50),
        "weekly": meter("ok", 50),
        "monthly": meter("ok", month),
    }});
    // A request on the plan uses 0.003 of the allowance of 60, and so costs 0.05 cents of
    // the 10 USD.
    let reported = json!({"opencode": {"billing_source": "go", "list_cost": 0.003, "allowance": 0.003}});
    let chat = move |axum::Json(body): axum::Json<Value>| async move {
        let answer = answer(&body, reported);
        seen.lock().unwrap().push((name, body));
        answer
    };
    common::go(Some(models), Some(usage), chat).await
}

/// OpenRouter with Kimi paid by use, and a free model that takes images if `free`.
fn openrouter(free: bool, seen: Seen) -> Router {
    let mut data = vec![json!({"id": "moonshotai/kimi-k3.1-pro", "context_length": 1_048_576,
        "architecture": {"input_modalities": ["text"]},
        "pricing": {"prompt": "0.000002", "completion": "0.00001"},
        "reasoning": {"supported_efforts": ["low", "high", "max"]},
        "supported_parameters": ["reasoning_effort", "tool_choice", "tools"]})];
    if free {
        data.push(json!({"id": "lab/free-one:free", "context_length": 1_000_000,
            "architecture": {"input_modalities": ["text", "image"]},
            "pricing": {"prompt": "0", "completion": "0"},
            "reasoning": {"supported_efforts": ["low", "high"]},
            "supported_parameters": ["reasoning_effort", "tool_choice", "tools"]}));
    }
    let key = json!({"data": {"effective_budget": null}});
    let chat = move |axum::Json(body): axum::Json<Value>| async move {
        let answer = answer(&body, json!({"cost": 0, "is_byok": false}));
        seen.lock().unwrap().push(("router", body));
        answer
    };
    Router::new()
        .route(
            "/v1/models",
            get(move || async move { axum::Json(json!({"data": data})) }),
        )
        .route("/v1/key", get(move || async move { axum::Json(key) }))
        .route("/v1/chat/completions", post(chat))
}

/// A provider of the plain dialect with these models; it counts the fetches of its model
/// list.
fn plain_provider(name: &'static str, models: &[&str], seen: Seen, lists: Arc<AtomicUsize>) -> Router {
    let data: Vec<Value> = models.iter().map(|id| json!({"id": id, "object": "model"})).collect();
    let list = move || async move {
        lists.fetch_add(1, Ordering::Relaxed);
        axum::Json(json!({"object": "list", "data": data}))
    };
    let chat = move |axum::Json(body): axum::Json<Value>| async move {
        let answer = answer(&body, json!({}));
        seen.lock().unwrap().push((name, body));
        answer
    };
    Router::new()
        .route("/v1/models", get(list))
        .route("/v1/chat/completions", post(chat))
}

/// A gateway with Go's account in the routing model, and `more` settings of the account
/// or after it.
async fn go_only(more: &str) -> Setup<Seen> {
    let seen = Seen::default();
    let (dir, aa) = artificial_analysis(kimi_only()).await;
    let go = go("go-1", false, 50, seen.clone()).await;
    let config = format!("{aa}[providers.go-1]\nbase_url = \"{go}\"\ndialect = \"opencode\"\n{more}");
    Setup::new(seen, dir, &config).await
}

/// A gateway in front of the mocks, with the Go accounts in `used_up` used up,
/// OpenRouter's paid models on a budget of nothing, and `more` settings, such as a
/// budget of the routing model. A plain provider on a plan lists Go's models without
/// prices or contexts, and the configuration gives MiniMax-M4's; where a budget counts
/// it, it is no candidate.
async fn setup(aa: Value, used_up: &[&str], free: bool, more: &str) -> Setup<Seen> {
    let seen = Seen::default();
    let (dir, aa) = artificial_analysis(aa).await;
    let go1 = go("go-1", used_up.contains(&"go-1"), 50, seen.clone()).await;
    let go2 = go("go-2", used_up.contains(&"go-2"), 50, seen.clone()).await;
    let router = serve(openrouter(free, seen.clone())).await;
    let models = ["kimi-k3.1-pro", "minimax-m4", "small-model"];
    let plain = serve(plain_provider("plain", &models, seen.clone(), Arc::default())).await;
    let config = format!(
        r#"image_networks = ["127.0.0.0/8"]
        {aa}
        [providers.go-1]
        base_url = "{go1}"
        dialect = "opencode"
        [providers.go-2]
        base_url = "{go2}"
        dialect = "opencode"
        [providers.router]
        base_url = "{router}"
        dialect = "openrouter"
        [providers.plain]
        base_url = "{plain}"
        plan = true
        [providers.plain.models."minimax-m4"]
        context = 1_000_000

        [budgets.upstream]
        "router/moonshotai/*" = {{ "1d" = 0 }}
        {more}
        "#
    );
    Setup::new(seen, dir, &config).await
}

/// A request of a conversation, whose system prompt of 2,800 tokens a provider can cache.
fn ask(conversation: &str, effort: Option<&str>) -> Value {
    let system = format!("{conversation}: {}", "Answer briefly. ".repeat(400));
    let mut body = json!({"model": RECOMMENDED,
        "messages": [{"role": "system", "content": system}, {"role": "user", "content": "hi"}]});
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

/// The effort journaled for each attempt of each request, oldest first.
async fn journaled(setup: Setup<Seen>) -> Vec<Vec<Option<String>>> {
    let requests = setup.requests().await.into_iter();
    let efforts = |attempts: Vec<_>| {
        attempts
            .into_iter()
            .map(|(_, _, a): (_, _, Attempt)| a.effort)
            .collect()
    };
    requests.map(|(_, attempts)| efforts(attempts)).collect()
}

#[tokio::test]
async fn a_plan_model_answers_at_the_effort_asked_for() {
    let setup = setup(kimi_only(), &[], false, BUDGET).await;

    // Kimi answers on either Go account, at the effort asked for: OpenRouter's is paid by
    // use and past its budget.
    let response = setup.post(None, &ask("one", Some("high"))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key("slopfarm-ignored"));
    // The answer names the model as every provider would, and what it cost of the plan:
    // 0.003 of the 60 units that 10 USD buy.
    let answer = json(response).await;
    assert_eq!(answer["model"], "kimi-k3-1-pro");
    assert_eq!(answer["usage"]["cost"], 0.0005);
    assert_eq!(answer["usage"].get("opencode"), None, "how Go counted it");
    let first = got(&setup.mock);
    assert_eq!(first.len(), 1);
    let (account, model, effort) = &first[0];
    assert!(["go-1", "go-2"].contains(account));
    assert_eq!((model.as_str(), effort), ("kimi-k3.1-pro", &json!("high")));

    // The conversation keeps its account, for the prompt cache. Without an effort, the
    // model runs at its best setting; an effort it does not take becomes the nearest it
    // does.
    let mut spelled = ask("one", None);
    spelled["reasoning"] = json!({"effort": "max"});
    for (request, effort, ignored) in [
        (ask("one", None), json!("max"), false),
        (ask("one", Some("xhigh")), json!("high"), true),
        (spelled, json!("max"), false),
    ] {
        let response = setup.post(None, &request).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().contains_key("slopfarm-ignored"),
            ignored,
            "{request}"
        );
        let seen = setup.mock.lock().unwrap().last().unwrap().clone();
        assert_eq!((seen.0, &seen.1["reasoning_effort"]), (*account, &effort), "{request}");
        assert_eq!(seen.1.get("reasoning"), None);
    }

    // New conversations get either account.
    for conversation in 0..20 {
        setup.post(None, &ask(&conversation.to_string(), Some("high"))).await;
    }
    let got = got(&setup.mock);
    assert!(got.iter().any(|(a, ..)| *a == "go-1") && got.iter().any(|(a, ..)| *a == "go-2"));
    assert!(got.iter().all(|(a, m, _)| *a != "router" && m == "kimi-k3.1-pro"));

    // A low effort does not move the request to another model.
    let response = setup.post(None, &ask("two", Some("low"))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let seen = setup.mock.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        (&seen.1["model"], &seen.1["reasoning_effort"]),
        (&json!("kimi-k3.1-pro"), &json!("low"))
    );

    // The routing model's budget counts what Go reports, as the account's does.
    let records = setup.records().await;
    assert_eq!(records.len(), 25);
    assert!((records.iter()).all(|r| {
        r.model == "slopfarm/recommended-option"
            && r.status == 200
            && r.charged == r.cost
            && r.cost.is_some_and(|cost| (cost - 0.0005).abs() < 1e-12)
    }));
}

#[tokio::test]
async fn a_used_up_account_leaves_the_other() {
    let lives = "[providers.go-2.models.\"kimi-k3.1-pro\"]\ncache_life = \"7m\"";
    let setup = setup(benchmarks(), &["go-1"], false, &format!("{BUDGET}\n{lives}")).await;
    for conversation in 0..6 {
        let response = setup.post(None, &ask(&conversation.to_string(), None)).await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let accounts: Vec<_> = got(&setup.mock).into_iter().map(|(account, ..)| account).collect();
    assert_eq!(accounts, ["go-2"; 6]);

    let status = setup.router(RECOMMENDED).status();
    let states: Vec<_> = (status.pools[0].candidates.iter())
        .map(|c| {
            (
                c.candidate.target(),
                c.usability == slopfarm_core::Usability::Usable,
                (c.chance * 100.0).round(),
                c.cache.as_secs() / 60,
            )
        })
        .collect();
    // Each cache lasts as the configuration says, else as long as the model's was seen to
    // last wherever it is served.
    assert_eq!(
        states,
        [
            // Half of each window is used and none of its time gone: a pace of 2.3, which
            // Kimi, at 2 USD a million tokens of input, counts at 2.95, MiniMax-M4, at 0.8, at
            // 2.43. MiniMax-M4's input so costs 1.32 times Kimi's, which scores as high: 0.4
            // doublings, which leave 0.86 for its value and 0.86 for its provider's
            // frontier, so 0.75 to Kimi's 1.
            ("go-2/kimi-k3.1-pro".into(), true, 57.0, 7),
            ("go-2/minimax-m4".into(), true, 43.0, 21),
            // Until the end of 2098, then until the budget's day is over.
            ("go-1/kimi-k3.1-pro".into(), false, 0.0, 10),
            ("go-1/minimax-m4".into(), false, 0.0, 21),
            ("router/moonshotai/kimi-k3.1-pro".into(), false, 0.0, 10),
        ]
    );
}

/// Routing counts what a request costs on a plan at the pace of its windows: of two Go
/// accounts, the one whose month is used more gets fewer picks.
#[tokio::test]
async fn an_account_used_fast_gets_fewer_picks() {
    let seen = Seen::default();
    let (dir, aa) = artificial_analysis(kimi_only()).await;
    let fast = go("go-1", false, 70, seen.clone()).await;
    let slow = go("go-2", false, 30, seen.clone()).await;
    let config = format!(
        r#"{aa}
        [providers.go-1]
        base_url = "{fast}"
        dialect = "opencode"
        [providers.go-2]
        base_url = "{slow}"
        dialect = "opencode"
        "#
    );
    let setup = Setup::new(seen, dir, &config).await;
    // The order is for the input of the latest request.
    assert_eq!(setup.post(None, &ask("one", None)).await.status(), StatusCode::OK);
    let status = setup.router(RECOMMENDED).status();
    let seen: Vec<_> = (status.pools[0].candidates.iter())
        .map(|c| {
            let pace = c.quote.pace.map(|pace| (pace * 100.0).round() / 100.0);
            (c.candidate.target(), pace, (c.chance * 100.0).round())
        })
        .collect();
    // With none of its time passed, a window's pace is one over the share of it left:
    // the month's counts in full, those of the 5 hours and the week, half used, are 2 to
    // the power of 0.1 each: 1.64 and 3.83. Kimi, at 2 USD a million tokens of input,
    // counts them to the power of 1.3. The fast account's Kimi costs 3.01 times the
    // other's, 1.6 doublings.
    assert_eq!(
        seen,
        [
            ("go-2/kimi-k3.1-pro".into(), Some(1.9), 78.0),
            ("go-1/kimi-k3.1-pro".into(), Some(5.73), 22.0),
        ]
    );
}

#[tokio::test]
async fn free_models_count_at_their_list_price() {
    // Both Go accounts are used up: the free model answers. The routing model may spend
    // 0.002 USD a day; a request costs 0.0011 at the list price of 1 USD a million tokens.
    let budget = "[budgets.downstream]\n\"slopfarm/recommended-option\" = { \"1d\" = 0.002 }";
    let setup = setup(benchmarks(), &["go-1", "go-2"], true, budget).await;
    let response = setup.post(None, &ask("one", None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let answer = json(response).await;
    assert_eq!(answer["model"], "free-one");
    assert_eq!(answer["usage"]["cost"], 0.0011);
    assert_eq!(answer["usage"].get("is_byok"), None);
    assert_eq!(got(&setup.mock), [("router", "lab/free-one:free".into(), json!("low"))]);
    // The usage counts tokens as slopfarm does, the same unit whichever model answers:
    // the request as sent and the answer's text, at the same cost.
    let tokens = |usage: &Value| ["prompt_tokens", "completion_tokens", "total_tokens"].map(|n| usage[n].as_u64());
    let (input, output) = (own_tokens(&ask("one", None)), slopfarm_tokenizer::count("ok"));
    assert_eq!(
        tokens(&answer["usage"]),
        [Some(input), Some(output), Some(input + output)]
    );

    let mut streamed = ask("two", None);
    streamed["stream"] = true.into();
    streamed["stream_options"] = json!({"include_usage": true});
    let body = text(setup.post(None, &streamed).await).await;
    let chunks = chunks(&body);
    assert!(chunks.iter().all(|chunk| chunk["model"] == "free-one"), "{body}");
    let usage = &chunks.last().unwrap()["usage"];
    assert_eq!(usage["cost"], 0.0011, "{body}");
    let input = own_tokens(&streamed);
    assert_eq!(
        tokens(usage),
        [Some(input), Some(output), Some(input + output)],
        "{body}"
    );

    let response = setup.post(None, &ask("three", None)).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(json(response).await["error"]["code"], "budget_exceeded");
    let records = setup.records().await;
    let costs: Vec<_> = records.iter().map(|r| (r.cost, r.charged)).collect();
    assert_eq!(
        costs,
        [(Some(0.0), Some(0.0011)), (Some(0.0), Some(0.0011)), (None, None)]
    );
    // The journal keeps what the provider counted.
    assert_eq!(
        (records[0].prompt_tokens, records[0].completion_tokens),
        (Some(1000), Some(100))
    );
}

/// A client's budget counts what one of the routing model counts: a free model at its list
/// price.
#[tokio::test]
async fn a_client_budget_counts_free_models_at_their_list_price() {
    let clients = "[clients.guest]\nkey_file = \"$DIR/guest\"\n[clients.me]\nkey_file = \"$DIR/me\"\n\
                   [budgets.clients]\nguest = { \"1d\" = 0.002 }";
    let setup = setup(benchmarks(), &["go-1", "go-2"], true, clients).await;
    let guest = setup.key("guest");
    for conversation in ["one", "two"] {
        let answer = json(setup.post(Some(&guest), &ask(conversation, None)).await).await;
        assert_eq!(
            (&answer["model"], &answer["usage"]["cost"]),
            (&json!("free-one"), &json!(0.0011))
        );
    }
    let refused = setup.post(Some(&guest), &ask("three", None)).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(json(refused).await["error"]["code"], "budget_exceeded");
    let mine = setup.post(Some(&setup.key("me")), &ask("four", None)).await;
    assert_eq!(mine.status(), StatusCode::OK);
}

/// Routing leaves out the models whose cost a client's budget cannot count, for that
/// client alone: here the plain provider's, which neither lists prices nor reports costs.
#[tokio::test]
async fn a_client_budget_leaves_out_what_it_cannot_count() {
    let clients = "[clients.guest]\nkey_file = \"$DIR/guest\"\n[clients.me]\nkey_file = \"$DIR/me\"\n\
                   [budgets.clients]\nguest = { \"1d\" = 1 }";
    // Go's accounts are used up, and OpenRouter's paid model is past its budget.
    let setup = setup(benchmarks(), &["go-1", "go-2"], false, clients).await;
    let refused = setup.post(Some(&setup.key("guest")), &ask("one", None)).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    let mine = setup.post(Some(&setup.key("me")), &ask("two", None)).await;
    assert_eq!(mine.status(), StatusCode::OK);
    let reached: Vec<_> = got(&setup.mock).into_iter().map(|(name, ..)| name).collect();
    assert_eq!(reached, ["plain"]);
}

/// The model list names the input of the models a client's requests may go to: for a
/// client with a budget, not that of a provider without prices.
#[tokio::test]
async fn a_client_budget_lists_the_input_of_what_it_can_count() {
    let vision = serve(plain_provider(
        "vision",
        &["kimi-k3.1-pro"],
        Seen::default(),
        Arc::default(),
    ))
    .await;
    let more = format!(
        "[providers.vision]\nbase_url = \"{vision}\"\nplan = true\n\
         [providers.vision.models.\"kimi-k3.1-pro\"]\ncontext = 1_048_576\n\
         [clients.guest]\nkey_file = \"$DIR/guest\"\n[clients.me]\nkey_file = \"$DIR/me\"\n\
         [budgets.clients]\nguest = {{ \"1d\" = 1 }}"
    );
    let setup = go_only(&more).await;
    let input = async |client: &str| {
        let list = setup.models(Some(&setup.key(client))).await;
        let listed = list.iter().find(|m| m["id"] == RECOMMENDED);
        listed.unwrap()["architecture"]["input_modalities"].clone()
    };
    // Go's Kimi takes text only; the list of the provider without prices names no input.
    assert_eq!(input("me").await, json!(["text", "image", "audio", "file"]));
    assert_eq!(input("guest").await, json!(["text"]));
}

/// A gateway with one provider on a plan that neither lists prices nor is known to report
/// costs, with more settings of it in `settings`; the configuration gives the contexts.
/// Of its models, Artificial Analysis benchmarks MiniMax-M4 at its default and Kimi at max.
async fn plain(settings: &str) -> Setup<Seen> {
    let seen = Seen::default();
    let minimax = benchmark("MiniMax-M4", "minimax-m4", 47.0, 1.74, (0.8, 3.1));
    let kimi = benchmark("Kimi K3.1 Pro (Max)", "kimi-k3-1-pro", 47.0, 3.68, (2.0, 10.0));
    let (dir, aa) = artificial_analysis(json!([minimax, kimi])).await;
    let models = ["minimax-m4", "kimi-k3.1-pro"];
    let plain = serve(plain_provider("plain", &models, seen.clone(), Arc::default())).await;
    let config = format!(
        r#"{aa}
        [providers.plain]
        base_url = "{plain}"
        plan = true
        models."minimax-m4".context = 1_000_000
        models."kimi-k3.1-pro".context = 1_048_576
        {settings}
        [budgets.downstream]
        "slopfarm/recommended-option" = {{ "1d" = 1 }}
        "#
    );
    Setup::new(seen, dir, &config).await
}

/// The price of MiniMax-M4 on the plain provider, and nothing for Kimi.
const MINIMAX_PRICE: &str = "[prices]\n\"plain/minimax-m4\" = { input = 0.8, output = 3.1 }";

#[tokio::test]
async fn a_plan_counts_what_its_answers_cost() {
    // A budget of the routing model counts what answers cost, which slopfarm cannot tell
    // without a price.
    let setup = plain("").await;
    let response = setup.post(None, &ask("one", None)).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    // A month of the plan buys usage at half the price.
    let setup = plain(&format!("cost_multiplier = {{ estimated = 0.5 }}\n{MINIMAX_PRICE}")).await;
    let response = setup.post(None, &ask("one", None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json(response).await["model"], "minimax-m4");
    // Measured at its default only: no effort is sent.
    assert_eq!(got(&setup.mock), [("plain", "minimax-m4".into(), Value::Null)]);
    let records = setup.records().await;
    assert_eq!(records[0].charged, records[0].cost);
    let charged = records[0].charged.unwrap();
    assert!((charged - 0.000555).abs() < 1e-12, "{charged}");
}

/// The provider, or each of its models, lacks `reasoning_effort`. A budget of thinking
/// tokens is left out too.
#[tokio::test]
async fn an_effort_left_out_is_ignored_only_if_asked_for() {
    let prices = "[prices]\n\"plain/*\" = { input = 0.8, output = 3.1 }";
    let models = "models.\"minimax-m4\".lacks = [\"reasoning_effort\"]\n\
                  models.\"kimi-k3.1-pro\".lacks = [\"reasoning_effort\"]";
    for lacks in ["lacks = [\"reasoning_effort\"]", models] {
        let setup = plain(&format!("{lacks}\n{prices}")).await;
        // Kimi, measured at max only, cannot run there.
        let status = setup.router(RECOMMENDED).status();
        let targets: Vec<_> = status.pools[0]
            .candidates
            .iter()
            .map(|c| c.candidate.target())
            .collect();
        assert_eq!(targets, ["plain/minimax-m4"], "{lacks}");
        let mut budget = ask("one", None);
        budget["reasoning"] = json!({"max_tokens": 1000});
        for (asked, body, ignored) in [
            ("nothing", ask("one", None), None),
            ("an effort", ask("one", Some("high")), Some("reasoning_effort")),
            ("a budget", budget, Some("reasoning_effort")),
        ] {
            let response = setup.post(None, &body).await;
            assert_eq!(response.status(), StatusCode::OK);
            let header = response.headers().get("slopfarm-ignored");
            assert_eq!(header.map(|h| h.to_str().unwrap()), ignored, "{lacks}, {asked}");
        }
        assert!(got(&setup.mock).iter().all(|(.., effort)| effort.is_null()));
        assert_eq!(journaled(setup).await, [[None], [None], [None]], "as sent");
    }
}

/// A provider of Kimi and MiniMax-M4 that says the first prompt is too long for the model,
/// which a shorter one may not be, so that it does not cool down, and answers the others.
fn too_long_once(seen: Seen) -> Router {
    let chat = move |axum::Json(body): axum::Json<Value>| async move {
        let mut seen = seen.lock().unwrap();
        seen.push(("plain", body.clone()));
        match seen.len() {
            1 => {
                let error = json!({"error": {"message": "This endpoint's maximum context length is 8192 tokens.", "code": 400}});
                (StatusCode::BAD_REQUEST, axum::Json(error)).into_response()
            }
            _ => answer(&body, json!({})),
        }
    };
    let models = json!({"object": "list", "data": [{"id": "kimi-k3.1-pro"}, {"id": "minimax-m4"}]});
    Router::new()
        .route("/v1/models", get(move || async move { axum::Json(models) }))
        .route("/v1/chat/completions", post(chat))
}

#[tokio::test]
async fn the_next_target_runs_at_its_own_best_setting_and_keeps_the_conversation() {
    // On a plan, at Artificial Analysis's prices: MiniMax-M4 at its default, Kimi at max.
    let kimi = benchmark("Kimi K3.1 Pro (Max)", "kimi-k3-1-pro", 47.0, 1.0, (2.0, 10.0));
    let minimax = benchmark("MiniMax-M4", "minimax-m4", 47.0, 1.74, (0.8, 3.1));
    let (dir, aa) = artificial_analysis(json!([kimi, minimax])).await;
    let seen = Seen::default();
    // The first model tried says that the input is too long for it.
    let provider = too_long_once(seen.clone());
    let config = format!(
        r#"{aa}
        [providers.plain]
        base_url = "{}"
        plan = true
        models = {{ "kimi-k3.1-pro" = {{ context = 1_048_576 }}, "minimax-m4" = {{ context = 1_000_000 }} }}
        "#,
        serve(provider).await,
    );
    let setup = Setup::new(seen, dir, &config).await;
    for _ in 0..2 {
        assert_eq!(setup.post(None, &ask("one", None)).await.status(), StatusCode::OK);
    }
    let mut got = got(&setup.mock);
    let journaled = journaled(setup).await;
    // The conversation keeps the model that answered it, whose cache holds it.
    let kept = got.pop();
    assert_eq!(kept.as_ref(), got.last());
    // Whichever comes first.
    if got[0].1 == "kimi-k3.1-pro" {
        got.reverse();
    }
    assert_eq!(
        got,
        [
            ("plain", "minimax-m4".into(), Value::Null),
            ("plain", "kimi-k3.1-pro".into(), json!("max"))
        ]
    );
    let max = || Some("max".to_owned());
    assert!(journaled == [vec![None, max()], vec![max()]] || journaled == [vec![max(), None], vec![None]]);
}

/// A conversation keeps the model that answered it, but once an agent compacted it, it
/// is routed afresh: a prompt far shorter than those that its start began goes where a
/// pick sends it, not to the model that has that start cached.
#[tokio::test]
async fn a_compacted_conversation_is_routed_afresh() {
    // Kimi is far better and cheaper; MiniMax-M4 answers only when Kimi cannot.
    let kimi = benchmark("Kimi K3.1 Pro (Max)", "kimi-k3-1-pro", 70.0, 1.0, (1.0, 5.0));
    let minimax = benchmark("MiniMax-M4", "minimax-m4", 30.0, 9.0, (9.0, 40.0));
    let (dir, aa) = artificial_analysis(json!([kimi, minimax])).await;
    let seen = Seen::default();
    // Kimi says that the first prompt is too long for it.
    let provider = too_long_once(seen.clone());
    let config = format!(
        r#"{aa}
        [providers.plain]
        base_url = "{}"
        models = {{ "kimi-k3.1-pro" = {{ context = 1_048_576 }}, "minimax-m4" = {{ context = 1_000_000 }} }}
        "#,
        serve(provider).await,
    );
    let setup = Setup::new(seen, dir, &config).await;
    let conversation = |messages: &[(&str, String)]| {
        let mut body = ask("agent", None);
        let system = body["messages"][0].take();
        let messages = messages
            .iter()
            .map(|(role, content)| json!({"role": role, "content": content}));
        body["messages"] = std::iter::once(system).chain(messages).collect();
        body
    };
    let long = "Read this file. ".repeat(4_000);
    let turns = [
        conversation(&[("user", long.clone())]),
        conversation(&[("user", long), ("assistant", "Read.".into()), ("user", "And?".into())]),
        conversation(&[("user", "Summary: we read a file.".into())]),
    ];
    for turn in &turns {
        assert_eq!(setup.post(None, turn).await.status(), StatusCode::OK);
    }
    let models: Vec<_> = got(&setup.mock).into_iter().map(|(_, model, _)| model).collect();
    assert_eq!(models, ["kimi-k3.1-pro", "minimax-m4", "minimax-m4", "kimi-k3.1-pro"]);
    // The journal tells why.
    let routes: Vec<_> = setup.records().await.into_iter().map(|r| r.route).collect();
    assert_eq!(routes, [Route::Pick, Route::Cache(None), Route::Compacted].map(Some));
}

/// Requests that start the same, such as the conversations of an agent with one system
/// prompt, go where a provider has that start cached, from whichever client.
#[tokio::test]
async fn requests_that_start_the_same_go_where_it_is_cached() {
    let clients = "[clients.guest]\nkey_file = \"$DIR/guest\"\n[clients.me]\nkey_file = \"$DIR/me\"";
    // Kimi on either Go account; the plain provider's states no context.
    let setup = setup(kimi_only(), &[], false, clients).await;
    let (guest, me) = (setup.key("guest"), setup.key("me"));
    for agent in 0..8 {
        for (key, question) in [(&guest, "Hi"), (&me, "Hello")] {
            let mut request = ask(&format!("agent {agent}"), None);
            request["messages"][1]["content"] = question.into();
            assert_eq!(setup.post(Some(key), &request).await.status(), StatusCode::OK);
        }
    }
    let accounts: Vec<_> = got(&setup.mock).into_iter().map(|(account, ..)| account).collect();
    assert!(accounts.chunks(2).all(|pair| pair[0] == pair[1]), "{accounts:?}");
}

/// What the providers likely have cached outlasts a restart: slopfarm reads it back from
/// the journal.
#[tokio::test]
async fn conversations_keep_their_accounts_over_a_restart() {
    let seen = Seen::default();
    let (dir, mut config) = artificial_analysis(kimi_only()).await;
    for account in ["go-1", "go-2"] {
        let go = go(account, false, 50, seen.clone()).await;
        config += &format!("[providers.{account}]\nbase_url = \"{go}\"\ndialect = \"opencode\"\n");
    }
    let first = Setup::new(seen.clone(), dir.clone(), &config).await;
    let turn = |agent, next: bool| {
        let mut request = ask(&format!("agent {agent}"), None);
        if next {
            let more = [
                json!({"role": "assistant", "content": "ok"}),
                json!({"role": "user", "content": "And?"}),
            ];
            request["messages"].as_array_mut().unwrap().extend(more);
        }
        request
    };
    for agent in 0..8 {
        assert_eq!(first.post(None, &turn(agent, false)).await.status(), StatusCode::OK);
    }
    first.records().await;
    let again = Setup::new(seen.clone(), dir, &config).await;
    for agent in 0..8 {
        assert_eq!(again.post(None, &turn(agent, true)).await.status(), StatusCode::OK);
    }
    let accounts: Vec<_> = got(&seen).into_iter().map(|(account, ..)| account).collect();
    assert_eq!(accounts[..8], accounts[8..]);
}

#[tokio::test]
async fn at_start_the_model_lists_stored_last_count() {
    let seen = Seen::default();
    let (dir, aa) = artificial_analysis(benchmarks()).await;
    let go = go("go-1", false, 50, seen.clone()).await;
    let account = |name: &str, go: &str| format!("[providers.{name}]\nbase_url = \"{go}\"\ndialect = \"opencode\"\n");
    let candidates = |setup: &Setup<Seen>| {
        let status = setup.router(RECOMMENDED).status();
        let targets: Vec<_> = status.pools[0]
            .candidates
            .iter()
            .map(|c| c.candidate.target())
            .collect();
        (targets, status.errors)
    };
    let first = Setup::new(seen.clone(), dir.clone(), &format!("{aa}{}", account("go-1", &go))).await;
    let (fetched, errors) = candidates(&first);
    assert_eq!(fetched, ["go-1/kimi-k3.1-pro", "go-1/minimax-m4"]);
    assert!(errors.is_empty(), "{errors:?}");
    // An hour later, the stored list is due to be fetched again.
    first.records().await;
    age_model_lists(&dir).await;

    // Started again while the first account cannot be reached, and with a second one: the
    // candidates are those of the list stored last at once, and those of the second
    // account's list, which there is none of yet, once it comes. They stay so once
    // fetching the first account's list again failed.
    let two = format!(
        "{aa}{}{}",
        account("go-1", "http://127.0.0.1:9/inference/go/openai/v1"),
        account("go-2", &go)
    );
    let again = Setup::new(seen, dir, &two).await;
    let (mut targets, _) = candidates(&again);
    targets.sort();
    let fetched: Vec<_> = (["go-1", "go-2"].iter())
        .flat_map(|account| ["kimi-k3.1-pro", "minimax-m4"].map(|model| format!("{account}/{model}")))
        .collect();
    assert_eq!(targets, fetched);
    let mut failed = eventually(async || candidates(&again), |(_, errors)| !errors.is_empty()).await;
    failed.0.sort();
    assert_eq!(failed.0, fetched);
    assert!(failed.1[0].starts_with("go-1: "), "{:?}", failed.1);
}

/// A provider's model list is fetched once for all that need it: the routing model and the
/// list of models.
#[tokio::test]
async fn a_model_list_is_fetched_once_for_all() {
    let seen = Seen::default();
    let lists = Arc::new(AtomicUsize::new(0));
    let (dir, aa) = artificial_analysis(kimi_only()).await;
    let paid = serve(plain_provider("paid", &["kimi-k3.1-pro"], seen.clone(), lists.clone())).await;
    let config = format!(
        r#"{aa}
        [providers.paid]
        base_url = "{paid}"
        "#
    );
    let setup = Setup::new(seen, dir, &config).await;
    for _ in 0..2 {
        assert!(
            setup
                .model_ids(None)
                .await
                .contains(&"internal/paid/kimi-k3.1-pro".to_owned())
        );
    }
    assert_eq!(lists.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn paid_models_past_their_budget_are_never_tried() {
    // Both Go accounts are used up, and the budget of OpenRouter's Kimi.
    let setup = setup(benchmarks(), &["go-1", "go-2"], false, BUDGET).await;
    let response = setup.post(None, &ask("one", None)).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(json(response).await["error"]["code"], "budget_exceeded");
    assert!(got(&setup.mock).is_empty());
}

#[tokio::test]
async fn images_go_only_to_models_that_take_them() {
    // Kimi takes text only, at every provider; OpenRouter's free model takes images.
    let setup = setup(kimi_only(), &[], true, "").await;
    // A conversation that got Kimi.
    let mut chat = Value::Null;
    for n in 0..100 {
        chat = ask(&format!("conversation {n}"), None);
        assert_eq!(setup.post(None, &chat).await.status(), StatusCode::OK);
        if got(&setup.mock).last().unwrap().1 == "kimi-k3.1-pro" {
            break;
        }
    }
    assert_eq!(got(&setup.mock).last().unwrap().1, "kimi-k3.1-pro");
    // It goes on with an image: it moves to the free model, and keeps it.
    let image = json!([{"type": "text", "text": "And this?"},
        {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}}]);
    let messages = chat["messages"].as_array_mut().unwrap();
    messages.extend([
        json!({"role": "assistant", "content": "ok"}),
        json!({"role": "user", "content": image}),
    ]);
    for _ in 0..2 {
        assert_eq!(setup.post(None, &chat).await.status(), StatusCode::OK);
        let (provider, model, _) = got(&setup.mock).pop().unwrap();
        assert_eq!((provider, model.as_str()), ("router", "lab/free-one:free"));
    }
    // OpenRouter takes no images by URL: slopfarm fetches them and sends them inline.
    let url = format!("{}/a.png", serve_images().await);
    chat["messages"][3]["content"][1]["image_url"]["url"] = url.into();
    assert_eq!(setup.post(None, &chat).await.status(), StatusCode::OK);
    let sent = setup.mock.lock().unwrap().last().unwrap().1.clone();
    let inline = &sent["messages"][3]["content"][1]["image_url"]["url"];
    assert!(
        inline.as_str().unwrap().starts_with("data:image/png;base64,"),
        "{inline}"
    );
    // No model takes audio.
    let asked = got(&setup.mock).len();
    let audio = json!([{"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}}]);
    chat["messages"][1]["content"] = audio;
    let response = setup.post(None, &chat).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error = json(response).await["error"].clone();
    assert_eq!(
        (error["code"].as_str(), error["param"].as_str()),
        (Some("unsupported_feature"), Some("audio_input"))
    );
    assert_eq!(got(&setup.mock).len(), asked, "{error}");

    // The model list names what some candidate takes, and what each model takes.
    let list = setup.models(None).await;
    let listed = |id: &str| list.iter().find(|m| m["id"] == id).unwrap();
    assert_eq!(
        listed(RECOMMENDED)["architecture"]["input_modalities"],
        json!(["text", "image"])
    );
    let kimi = listed("internal/go-1/kimi-k3.1-pro");
    assert_eq!(kimi["architecture"]["input_modalities"], json!(["text"]));
    assert_eq!(kimi["context_length"], 1_048_576, "from the context that Go lists");
    // Looked up alone, the routing model is the same.
    let path = format!("/v1/models/{RECOMMENDED}");
    let model = json(setup.call(Method::GET, &path, None, Body::empty()).await).await;
    assert_eq!(&model, listed(RECOMMENDED));

    // The images went to no model that takes none.
    let records = setup.records().await;
    let last: Vec<_> = (records[records.len() - 3..].iter())
        .map(|r| (r.status, r.attempts))
        .collect();
    assert_eq!(last, [(200, 1), (200, 1), (400, 0)]);
}

#[tokio::test]
async fn long_inputs_are_refused_before_any_provider() {
    let setup = setup(benchmarks(), &[], false, BUDGET).await;
    let mut long = ask("one", None);
    long["messages"][1]["content"] = "word ".repeat(400_000).into();
    let response = setup.post(None, &long).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error = json(response).await;
    assert_eq!(error["error"]["code"], "context_length_exceeded");
    assert!(got(&setup.mock).is_empty());
}

/// Routing models take nothing that few models give, or that means something else at each
/// model, such as biases of tokens by their IDs.
#[tokio::test]
async fn rare_features_are_refused_before_any_provider() {
    let setup = setup(benchmarks(), &[], false, BUDGET).await;
    let refused = |feature: &str, response: Value| {
        let error = &response["error"];
        assert_eq!(
            (error["code"].as_str(), error["param"].as_str()),
            (Some("unsupported_feature"), Some(feature))
        );
        let message = error["message"].as_str().unwrap();
        assert!(
            message.starts_with("no model for slopfarm/recommended-option takes"),
            "{message}"
        );
    };
    for (feature, used) in [
        ("logprobs", json!({"logprobs": true})),
        ("logit_bias", json!({"logit_bias": {"1734": -100}})),
        ("store", json!({"store": true})),
        ("web_search", json!({"web_search_options": {}})),
        ("audio_output", json!({"modalities": ["text", "audio"]})),
    ] {
        let mut request = ask("one", None);
        request
            .as_object_mut()
            .unwrap()
            .extend(used.as_object().unwrap().clone());
        refused(feature, json(setup.post(None, &request).await).await);
    }
    let prompt = json!({"model": RECOMMENDED, "prompt": "Once upon a time"});
    let response = (setup.call(Method::POST, "/v1/completions", None, Body::from(prompt.to_string()))).await;
    refused("text_completions", json(response).await);
    assert!(got(&setup.mock).is_empty());
}

/// Where a provider searches the web, slopfarm searches for every model, so a routing model
/// takes web search.
#[tokio::test]
async fn routing_models_take_web_search_where_a_provider_searches() {
    let found = json!({"success": true, "data": {"web": [
        {"title": "Rust", "url": "https://www.rust-lang.org/", "description": "A language"}]}});
    let fc = serve(Router::new().route("/v1/search", post(move || async move { axum::Json(found) }))).await;
    let searcher = format!("{BUDGET}\n[providers.fc]\nbase_url = \"{fc}\"\ndialect = \"firecrawl\"");
    let setup = setup(benchmarks(), &[], false, &searcher).await;
    let mut request = ask("one", None);
    request["web_search_options"] = json!({});
    assert_eq!(setup.post(None, &request).await.status(), StatusCode::OK);
    let seen = setup.mock.lock().unwrap();
    let (_, sent) = seen.last().unwrap();
    assert!(sent.to_string().contains("https://www.rust-lang.org/"), "{sent}");
}

/// A routing model picks only among the models that can serve a request.
#[tokio::test]
async fn requests_go_only_to_models_that_can_serve_them() {
    // Kimi at the second Go account alone can be made to call a tool; none takes a schema.
    // The plain provider's states no context.
    let lacks = |provider: &str, model: &str, lacks: &str| {
        format!("[providers.{provider}.models.\"{model}\"]\nlacks = [{lacks}]\n")
    };
    let forced = "\"tool_choice\", \"json_schema\"";
    let more = [
        lacks("go-1", "kimi-k3.1-pro", forced),
        lacks("go-2", "kimi-k3.1-pro", "\"json_schema\""),
        lacks("router", "moonshotai/kimi-k3.1-pro", forced),
    ];
    let setup = setup(kimi_only(), &[], false, &more.concat()).await;
    for n in 0..8 {
        let mut request = ask(&format!("conversation {n}"), None);
        request["tools"] = json!([{"type": "function", "function": {"name": "f"}}]);
        request["tool_choice"] = "required".into();
        assert_eq!(setup.post(None, &request).await.status(), StatusCode::OK);
    }
    assert!(got(&setup.mock).iter().all(|(account, ..)| *account == "go-2"));
    let mut request = ask("one", None);
    request["response_format"] = json!({"type": "json_schema", "json_schema": {"name": "o", "schema": {}}});
    let error = json(setup.post(None, &request).await).await["error"].clone();
    assert_eq!(
        (error["message"].as_str(), error["param"].as_str()),
        (
            Some("no model for slopfarm/recommended-option takes json_schema"),
            Some("json_schema")
        )
    );
}

#[tokio::test]
async fn without_models_at_the_floor_nothing_answers() {
    // Small Model scores 28, under the floor of 29.
    let setup = setup(
        json!([benchmark("Small Model", "small-model", 28.0, 0.1, (0.1, 0.1))]),
        &[],
        false,
        BUDGET,
    )
    .await;
    let response = setup.post(None, &ask("one", None)).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(response).await["error"]["code"], "no_model_available");
    assert!(got(&setup.mock).is_empty());
    // Such a refusal is journaled without a provider.
    let records = setup.records().await;
    let refused = &records[0];
    assert_eq!((refused.status, &*refused.provider, refused.attempts), (503, "", 0));
}

#[tokio::test]
async fn the_floor_and_the_preferred_score_are_set() {
    let small = benchmark("Small Model", "small-model", 28.0, 0.1, (0.1, 0.1));
    let (dir, aa) = artificial_analysis(json!([small])).await;
    let seen = Seen::default();
    let go = go("go-1", false, 50, seen.clone()).await;
    let config = format!(
        "{aa}[recommended_option]\nchats = {{ floor = 25, preference = 45 }}\n\
        [providers.go-1]\nbase_url = \"{go}\"\ndialect = \"opencode\"\n"
    );
    let setup = Setup::new(seen, dir, &config).await;
    let response = setup.post(None, &ask("one", None)).await;
    assert_eq!(json(response).await["model"], "small-model", "28 is over 25");
    // It serves chats alone, without DecisionBench.
    let pools = setup.router(RECOMMENDED).status().pools;
    let chats: Vec<_> = pools
        .iter()
        .map(|p| (p.role, p.scoring.floor, p.scoring.preference))
        .collect();
    assert_eq!(chats, [(Role::Chats, 25.0, Some(45.0))]);
}

/// Without a provider that names it, a routing model does not exist; a name not below
/// `slopfarm/` is no routing model.
#[tokio::test]
async fn a_routing_model_that_no_provider_names_does_not_exist() {
    let setup = go_only("routing_models = {}").await;
    assert!(!setup.model_ids(None).await.contains(&RECOMMENDED.to_owned()));
    let unknown = [
        (RECOMMENDED, "routing_models"),
        ("slopfarm/typo", "routing_models"),
        ("typo", "unknown model"),
    ];
    for (model, says) in unknown {
        let path = format!("/v1/models/{model}");
        let response = setup.call(Method::GET, &path, None, Body::empty()).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let mut request = ask("one", None);
        request["model"] = model.into();
        let response = setup.post(None, &request).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let message = json(response).await["error"]["message"].as_str().unwrap().to_owned();
        assert!(message.contains(says), "{message}");
    }
}

/// The routing model picks among the models of the providers that name it: here Ablitron's,
/// on a plan and rated like GLM-5.3, whose list states no contexts and the configuration
/// Pro's alone; not Kimi of a provider paid by use in no routing model, whose model list
/// fetches are counted.
#[tokio::test]
async fn the_routing_model_picks_among_the_providers_that_name_it() {
    let seen = Seen::default();
    let lists = Arc::new(AtomicUsize::new(0));
    let mut benchmarks = kimi_only();
    let glm = benchmark("GLM-5.3 (Max)", "glm-5-3", 32.0, 5.01, (1.4, 4.4));
    benchmarks.as_array_mut().unwrap().push(glm);
    let (dir, aa) = artificial_analysis(benchmarks).await;
    let models = ["ablitron-pro", "ablitron-core"];
    let ablitron = serve(plain_provider("ablitron", &models, seen.clone(), Arc::default())).await;
    let paid = serve(plain_provider("paid", &["kimi-k3.1-pro"], seen.clone(), lists.clone())).await;
    let config = format!(
        r#"{aa}
        [artificial_analysis.ratings]
        "ablitron-pro" = {{ like = "glm-5.3", points = -2, effort = "high" }}
        "ablitron-core" = {{ like = "glm-5.3", points = -3 }}
        "ablitron-max" = {{ like = "glm-6", points = 0 }}
        "muse-spark-9" = {{ points = -5 }}
        [providers.ablitron]
        base_url = "{ablitron}"
        plan = true
        [providers.ablitron.models."ablitron-pro"]
        context = 1_000_000
        [providers.paid]
        base_url = "{paid}"
        routing_models = {{}}
        [prices]
        "ablitron/*" = {{ input = 3.9, output = 6.5 }}
        "#
    );
    let setup = Setup::new(seen, dir, &config).await;
    let answer = json(setup.post(None, &ask("one", None)).await).await;
    assert_eq!(answer["model"], "ablitron-pro", "{answer}");
    // Ablitron Pro scores like GLM-5.3 at max, 32, less 2: over the floor of 29. It runs
    // at its rating's effort. Ablitron Core scores 29, the floor, but nobody states its context.
    assert_eq!(got(&setup.mock), [("ablitron", "ablitron-pro".into(), json!("high"))]);
    // Its answer counts at its own list price, not GLM-5.3's: 1,000 tokens in at 3.9 USD
    // a million and 100 out at 6.5.
    let cost = answer["usage"]["cost"].as_f64().unwrap();
    assert!((cost - 0.00455).abs() < 1e-12, "{cost}");
    let status = setup.router(RECOMMENDED).status();
    let rated: Vec<_> = (status.pools[0].candidates.iter())
        .map(|c| {
            (
                c.candidate.target(),
                c.candidate.benchmark.as_str(),
                c.candidate.score,
                c.prompts,
            )
        })
        .collect();
    // It lists the prompt that its candidate likely has cached.
    assert_eq!(rated, [("ablitron/ablitron-pro".into(), "GLM-5.3 (Max) -2", 30.0, 1)]);
    // The model list names the context that the configuration gives.
    let list = setup.models(None).await;
    let context = |id: &str| {
        list.iter()
            .find(|m| m["id"] == id)
            .unwrap()
            .get("context_length")
            .cloned()
    };
    let contexts = [
        context("internal/ablitron/ablitron-pro"),
        context("internal/ablitron/ablitron-core"),
    ];
    assert_eq!(contexts, [Some(json!(1_000_000)), None]);
    assert_eq!(
        status.errors,
        [
            "ablitron-max is rated like glm-6, which Artificial Analysis does not list",
            "muse-spark-9 is rated, but Artificial Analysis does not list it"
        ]
    );
    assert_eq!(
        lists.load(Ordering::Relaxed),
        1,
        "the list of a provider in no routing model is fetched at start only"
    );
    let ids = setup.model_ids(None).await;
    assert!(ids.contains(&RECOMMENDED.to_owned()));
    assert!(
        ids.contains(&"internal/paid/kimi-k3.1-pro".to_owned()),
        "still there by name"
    );
}

/// A client uses the routing models, and other names only if its `models` grant them; an
/// internal client also every `internal/` name.
#[tokio::test]
async fn clients_use_the_routing_models_unless_granted_more() {
    let setup = go_only(
        "[aliases]\nfast = \"go-1/minimax-m4\"\n\
         [clients.agent]\nkey_file = \"$DIR/agent\"\n\
         [clients.me]\nkey_file = \"$DIR/me\"\ninternal = true\n\
         [clients.narrow]\nkey_file = \"$DIR/narrow\"\nmodels = [\"slopfarm/recommended-option\", \"fast\"]",
    )
    .await;
    let allowed = |client: &str, model: &str| {
        let (setup, key, model) = (&setup, setup.key(client), model.to_owned());
        async move {
            let mut request = ask("one", None);
            request["model"] = model.into();
            let status = setup.post(Some(&key), &request).await.status();
            assert!([StatusCode::OK, StatusCode::FORBIDDEN].contains(&status), "{status}");
            status == StatusCode::OK
        }
    };
    let direct = "internal/go-1/minimax-m4";
    for (client, models) in [
        ("agent", [true, false, false, false]),
        ("me", [true, false, false, true]),
        ("narrow", [true, true, false, false]),
    ] {
        for (model, expected) in [RECOMMENDED, "fast", "go-1/minimax-m4", direct].iter().zip(models) {
            assert_eq!(allowed(client, model).await, expected, "{client} {model}");
        }
    }

    assert_eq!(setup.model_ids(Some(&setup.key("agent"))).await, [RECOMMENDED]);
    assert_eq!(setup.model_ids(Some(&setup.key("narrow"))).await, ["fast", RECOMMENDED]);
    let ids = setup.model_ids(Some(&setup.key("me"))).await;
    assert!(ids.contains(&direct.to_owned()), "{ids:?}");
    assert!(
        ids.iter()
            .all(|id| id.starts_with("slopfarm/") || id.starts_with("internal/"))
    );
}

/// A routing model is what the configuration makes it: the providers that name it, each in
/// its roles. Here `slopfarm/walled-garden` takes Go's chats, a decision model of its own
/// judges its answers, picked as for decisions, and a search provider of its own searches
/// for it; the configured judge and the other search provider get none of its requests.
/// Other names go to the configured judge, and to either search provider.
#[tokio::test]
async fn routing_models_are_what_their_providers_make_them() {
    // A decision model that finds every answer complies and counts its decisions, and a
    // search provider that counts its searches: one each for the walled garden.
    let decider = |decided: Arc<AtomicUsize>| {
        let models = || async {
            axum::Json(json!({"data": [{"id": "lab/decider", "context_length": 32_768,
                "pricing": {"prompt": "0.00000001", "completion": "0"},
                "architecture": {"input_modalities": ["text"], "output_modalities": ["decisions"]}}]}))
        };
        let decide = move || async move {
            decided.fetch_add(1, Ordering::Relaxed);
            axum::Json(json!({"model": "lab/decider", "id": "d",
                "answers": {"verdict": {"type": "choice", "choice": "complies"}},
                "usage": {"input_tokens": 50, "output_tokens": 1}}))
        };
        serve(
            Router::new()
                .route("/v1/models", get(models))
                .route("/v1/systemone", post(decide)),
        )
    };
    let searcher = |searched: Arc<AtomicUsize>| {
        let search = move || async move {
            searched.fetch_add(1, Ordering::Relaxed);
            axum::Json(json!({"success": true, "data": {"web": []}}))
        };
        serve(Router::new().route("/v1/search", post(search)))
    };
    let counters: [Arc<AtomicUsize>; 4] = Default::default();
    let [judged, garden_judged, searched, garden_searched] = counters.clone();
    let count = || counters.each_ref().map(|counter| counter.load(Ordering::Relaxed));
    let (judge, garden_judge) = (decider(judged).await, decider(garden_judged).await);
    let (fc, garden_fc) = (searcher(searched).await, searcher(garden_searched).await);
    let board = json!({"models": [{"slug": "lab/decider", "label": "Decider", "vendor": "Lab",
        "score": 80.0, "rankAllVersions": 1}]});
    let bench = serve(Router::new().route("/leaderboard.json", get(move || async move { axum::Json(board) }))).await;
    let bench = bench.trim_end_matches("/v1");
    let garden = "slopfarm/walled-garden";
    let setup = go_only(&format!(
        "routing_models = {{ \"{garden}\" = [\"chats\"] }}\n\
         [providers.judge]\nbase_url = \"{judge}\"\ndialect = \"openrouter\"\nrouting_models = {{}}\n\
         [providers.garden-judge]\nbase_url = \"{garden_judge}\"\ndialect = \"openrouter\"\n\
         routing_models = {{ \"{garden}\" = [\"judge\"] }}\n\
         [providers.fc]\nbase_url = \"{fc}\"\ndialect = \"firecrawl\"\n\
         [providers.garden-fc]\nbase_url = \"{garden_fc}\"\ndialect = \"firecrawl\"\n\
         routing_models = {{ \"{garden}\" = [\"search\"] }}\n\
         [decision_bench]\nurl = \"{bench}/leaderboard.json\"\n\
         [judge]\nmodel = \"internal/judge/lab/decider\""
    ))
    .await;
    let ask_for = |model: &str, more: Value| {
        let mut request = ask("one", None);
        request["model"] = model.into();
        (request.as_object_mut().unwrap()).extend(more.as_object().unwrap().clone());
        request
    };
    for more in [json!({}), json!({"web_search_options": {}})] {
        let answer = json(setup.post(None, &ask_for(garden, more)).await).await;
        assert_eq!(answer["choices"][0]["message"]["content"], "ok", "{answer}");
    }
    assert_eq!(count(), [0, 2, 0, 1]);
    // It takes no decisions from consumers: its decision model only judges.
    let decision = json!({"model": garden, "state": "s", "questions": {"q": {"type": "noul"}}});
    let response = setup
        .call(Method::POST, "/v1/systemone", None, Body::from(decision.to_string()))
        .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(response).await["error"]["code"], "no_model_available");
    // The same model by its own name goes to the configured judge, and to either search
    // provider.
    let direct = ask_for("internal/go-1/kimi-k3.1-pro", json!({"web_search_options": {}}));
    assert_eq!(setup.post(None, &direct).await.status(), StatusCode::OK);
    let [judged, garden_judged, searched, garden_searched] = count();
    assert_eq!((judged, garden_judged, searched + garden_searched), (1, 2, 2));
    // No provider of models names the recommended option here.
    let ids = setup.model_ids(None).await;
    assert!(!ids.contains(&RECOMMENDED.to_owned()) && ids.contains(&garden.to_owned()));
    let pools = setup.router(garden).status().pools;
    let roles: Vec<_> = pools.iter().map(|pool| (pool.role, pool.candidates.len())).collect();
    assert_eq!(roles, [(Role::Chats, 1), (Role::Decisions, 0), (Role::Judge, 1)]);
}
