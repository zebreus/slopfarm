//! A provider whose key is a sign-in, Codex: chats go to the Responses API with the access
//! token of the sign-in that the database keeps, encrypted reasoning comes back to it, and
//! its plan's windows limit it, with a share of the plan that slopfarm learns from them.
//! Against a mock of Codex's backend.

mod common;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use common::{Setup, chunks, eventually, serve, sse, temp_dir, text};
use slopfarm_core::{Config, Gateway, Learned, Source, Store};
use slopfarm_upstream::Tokens;

/// The bodies that the backend got.
type Seen = Arc<Mutex<Vec<Value>>>;

/// An access token of the account `acct-1` on the `pro` plan, unsigned.
fn access() -> String {
    let claims = json!({"exp": 1_900_000_000, "https://api.openai.com/auth": {"chatgpt_account_id": "acct-1",
        "chatgpt_plan_type": "pro"}});
    format!("e30.{}.", URL_SAFE_NO_PAD.encode(claims.to_string()))
}

/// Codex's backend: it answers "Hi" with encrypted reasoning after 200 ms, lists one model
/// and reports a week that is a quarter used, and a point more after each answer. It
/// refuses requests without the access token.
fn codex(seen: Seen) -> Router {
    let expected = format!("Bearer {}", access());
    let week = Arc::new(AtomicU32::new(25));
    let used = week.clone();
    let respond = move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
        if headers.get(header::AUTHORIZATION).is_none_or(|auth| *auth != expected) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        assert_eq!(headers["chatgpt-account-id"], "acct-1");
        assert_eq!(
            headers["session-id"].to_str().unwrap(),
            body["prompt_cache_key"],
            "Codex keeps the requests of a session where its cache is"
        );
        seen.lock().unwrap().push(body);
        tokio::time::sleep(Duration::from_millis(200)).await;
        used.fetch_add(1, Ordering::SeqCst);
        let events = [
            json!({"type": "response.created", "response": {"id": "resp_1", "created_at": 1, "model": "gpt-6-sol"}}),
            json!({"type": "response.output_item.done", "output_index": 0,
                "item": {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "blob-1"}}),
            json!({"type": "response.output_text.delta", "output_index": 1, "delta": "Hi"}),
            json!({"type": "response.completed", "response": {"usage": {"input_tokens": 20,
                "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 9,
                "output_tokens_details": {"reasoning_tokens": 8}, "total_tokens": 29}}}),
        ];
        sse(events.iter().map(|event| format!("{event}"))).into_response()
    };
    let models = || async {
        axum::Json(
            json!({"models": [{"slug": "gpt-6-sol", "visibility": "list", "max_context_window": 872_000,
            "input_modalities": ["text", "image"], "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}]}]}),
        )
    };
    let usage = move || {
        let used = week.load(Ordering::SeqCst);
        async move {
            axum::Json(
                json!({"plan_type": "pro", "rate_limit": {"allowed": true, "limit_reached": false,
            "primary_window": {"used_percent": used, "limit_window_seconds": 604_800, "reset_at": 1_900_000_000},
            "secondary_window": null}}),
            )
        }
    };
    Router::new()
        .route("/backend-api/codex/responses", post(respond))
        .route("/backend-api/codex/models", get(models))
        .route("/backend-api/wham/usage", get(usage))
}

/// The mock of Codex's backend, and a directory whose database keeps a sign-in to it.
async fn signed_in() -> (Seen, String, std::path::PathBuf) {
    let seen = Seen::default();
    let base = serve(codex(seen.clone())).await.replace("/v1", "/backend-api/codex");
    let dir = temp_dir();
    let tokens = Tokens {
        id_token: None,
        access_token: access(),
        refresh_token: "r".into(),
    };
    let store = Store::open(&dir.join("journal.db")).await.unwrap();
    store.sign_in("codex", &tokens).await.unwrap();
    (seen, base, dir)
}

#[tokio::test]
async fn a_signed_in_plan_answers_chats_with_reasoning_for_the_next_turn() {
    let (seen, base, dir) = signed_in().await;
    let config = format!(
        r#"
        [providers.codex]
        base_url = "{base}"
        dialect = "codex"
        plan = true
        "#
    );
    let setup = Setup::new(seen, dir, &config).await;

    let [status] = &setup.sign_ins.status()[..] else {
        panic!("one sign-in")
    };
    assert_eq!(
        (status.account.as_deref(), status.plan.as_deref()),
        (Some("acct-1"), Some("pro"))
    );
    let limits = setup.limits.status().await;
    let week = &limits[0].windows.as_ref().unwrap().1[0];
    assert_eq!((week.name.as_str(), week.used), ("week", 0.25));

    let ask = |messages: Value| {
        json!({"model": "internal/codex/gpt-6-sol", "stream": true, "messages": messages,
        "reasoning_effort": "high", "temperature": 0.2})
    };
    let first = json!([{"role": "system", "content": "Be brief."}, {"role": "user", "content": "Say hi"}]);
    let answer = setup.post(None, &ask(first.clone())).await;
    assert_eq!(answer.status(), StatusCode::OK);
    let chunks = chunks(&text(answer).await);
    let delta = |name: &str| chunks.iter().find_map(|c| c["choices"][0]["delta"].get(name).cloned());
    assert_eq!(delta("content"), Some(json!("Hi")));
    let details = delta("reasoning_details").unwrap();
    assert_eq!(details[0]["data"], "blob-1");

    let mut second = first.as_array().unwrap().clone();
    second.push(json!({"role": "assistant", "content": "Hi", "reasoning_details": details}));
    second.push(json!({"role": "user", "content": "Again"}));
    assert!(text(setup.post(None, &ask(json!(second))).await).await.contains("Hi"));

    let bodies = setup.mock.lock().unwrap().clone();
    let [first, second] = &bodies[..] else {
        panic!("two requests")
    };
    assert_eq!(first["input"][0]["role"], "developer", "Codex takes no system messages");
    assert_eq!(first["reasoning"], json!({"effort": "high", "summary": "auto"}));
    assert!(first.get("temperature").is_none(), "a hint that Codex rejects");
    assert_eq!(
        second["input"][2],
        json!({"type": "reasoning", "summary": [], "encrypted_content": "blob-1"}),
        "the reasoning goes back to the target that wrote it"
    );
    assert_eq!(
        first["prompt_cache_key"], second["prompt_cache_key"],
        "one start, one cache"
    );

    let records = setup.records().await;
    let usage: Vec<_> = records.iter().map(|r| (r.prompt_tokens, r.reasoning_tokens)).collect();
    assert_eq!(usage, [(Some(20), Some(8)), (Some(20), Some(8))]);
}

/// With its price, the plan's week holds its part of it: 7 days of a month of 365.25 / 12
/// days, of 55 USD, 12.649 USD. Each answer takes a point of it, 0.12649 USD of the plan,
/// and costs 1 USD at API prices. Before any use, a hundredth of a month of the plan, 0.55
/// USD, counts as used at the estimated share of 0.021, for 26.19 USD at API prices.
#[tokio::test]
async fn a_plan_learns_what_its_requests_use_of_it() {
    let (seen, base, dir) = signed_in().await;
    let config = format!(
        r#"
        [providers.codex]
        base_url = "{base}"
        dialect = "codex"
        plan_price = 55
        [prices]
        "codex/gpt-6-sol" = {{ input = 5000, output = 100000 }}
        "#
    );
    let setup = Setup::new(seen, dir.clone(), &config).await;
    let learned = async || setup.limits.status().await[0].learned.unwrap();
    assert_eq!(learned().await, (0.021, Learned::default()), "the estimate at first");

    let ask = json!({"model": "internal/codex/gpt-6-sol", "stream": true,
        "messages": [{"role": "user", "content": "Say hi"}]});
    let week = 7.0 / (365.25 / 12.0);
    for used in [1.0, 2.0] {
        assert!(text(setup.post(None, &ask).await).await.contains("Hi"));
        eventually(learned, |(_, learned)| learned.usd == used).await;
    }
    let (share, used) = learned().await;
    assert!((used.months - 0.02 * week).abs() < 1e-9, "{used:?}");
    // (0.02 × 0.23 + 0.01) × 55 USD of the plan for 28.19 USD at API prices.
    assert!((share - 0.02848).abs() < 1e-5, "{share}");

    let models = &setup.limits.status().await[0].models;
    let left: Vec<_> = models.iter().map(|m| (m.model.as_str(), m.usd.round())).collect();
    assert_eq!(
        left,
        [("gpt-6-sol", 333.0)],
        "75% of 12.649 USD of the plan, as read first, at the share"
    );
    let again = Setup::new(Seen::default(), dir, &config).await;
    assert_eq!(
        again.limits.status().await[0].learned.unwrap(),
        (share, used),
        "after a restart"
    );

    // The first answer counts at the estimate, the second at the share learned from the
    // first: (0.01 × 0.23 + 0.01) × 55 / 27.19.
    let costs: Vec<_> = (setup.records().await.iter())
        .map(|r| (r.cost.unwrap() * 10_000.0).round() / 10_000.0)
        .collect();
    assert_eq!(costs, [0.021, 0.0249]);
}

#[tokio::test]
async fn a_provider_that_signs_in_takes_no_key_file() {
    let config = r#"
        [providers.codex]
        base_url = "https://chatgpt.com/backend-api/codex"
        api_key_file = "/run/secrets/codex"
    "#;
    let config = Config::parse(config, Source::Builtin).unwrap();
    let store = Store::open(&temp_dir().join("journal.db")).await.unwrap();
    let (journal, _writer) = store.journal(config.retention()).unwrap();
    let error = Gateway::new(&config, journal, store).await.unwrap_err();
    assert!(error.to_string().contains("signs in on the dashboard"), "{error}");
}
