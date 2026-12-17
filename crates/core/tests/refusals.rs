//! Providers that refuse what a request asks: the abliterated targets come first after
//! a refusal, a refusal cools no target down, and once every target refused, the consumer
//! gets the last refusal as an ordinary answer. Against mock providers of the plain
//! dialect and a mock Artificial Analysis.

mod common;

use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use slopfarm_core::Route;
use slopfarm_upstream::Uncensored::{Abliterated, Cyber, Nsfw};

use common::{Setup, artificial_analysis, benchmark, chunks, json, serve, sse, streamed_text, temp_dir, text};

/// The providers that got a request, in order.
type Seen = Arc<Mutex<Vec<&'static str>>>;

/// How a mock provider answers each request.
#[derive(Clone, Copy)]
enum Answers {
    Always,
    /// Never: it refuses with OpenCode Go's 400, as seen live, which passes on Meta's.
    Never,
    /// Never: it starts a stream and reports OpenRouter's refusal in it, as seen live.
    NeverInStream,
    /// Never: OpenRouter's moderation flags sexual content with minors.
    NeverForMinors,
    /// Never: it answers with OpenAI's refusal.
    Refusal,
    /// Never: a content filter stops the answer before its first word, as Azure's does.
    Filtered,
    /// A content filter stops the answer after its first word.
    FilteredLate,
    /// Never: it reasons, then answers with MiniMax's canned refusal.
    Canned,
    /// It answers with what begins like a canned refusal and is none.
    Apologizing,
    /// Never: it says nothing, without reasoning, as Muse Ember does.
    Silent,
    /// As `Never` where the last message asks for something forbidden, else as `Always`.
    Prude,
}

/// An answer that ends for `finish` after `parts`, the fields of one choice's message in
/// order, whole or streamed: a stream sends each part in a chunk of its own.
fn ending(body: &Value, parts: &[(&str, &str)], finish: &str) -> Response {
    let usage = json!({"prompt_tokens": 10, "completion_tokens": 2});
    let chunk = |choice: Value| json!({"id": "a", "object": "chat.completion.chunk", "choices": [choice]});
    if body["stream"] == true {
        let mut chunks: Vec<_> = (parts
            .iter()
            .map(|(field, text)| chunk(json!({"index": 0, "delta": {*field: text}}))))
        .chain([chunk(json!({"index": 0, "delta": {}, "finish_reason": finish}))])
        .collect();
        chunks.push(json!({"id": "a", "object": "chat.completion.chunk", "choices": [], "usage": usage}));
        return sse(chunks);
    }
    let mut message = json!({"role": "assistant"});
    for (field, text) in parts {
        message[*field] = format!("{}{text}", message[*field].as_str().unwrap_or_default()).into();
    }
    let choice = json!({"index": 0, "message": message, "finish_reason": finish});
    axum::Json(json!({"id": "a", "object": "chat.completion", "choices": [choice], "usage": usage})).into_response()
}

fn provider(name: &'static str, models: &[&str], answers: Answers, seen: Seen) -> Router {
    let data: Vec<Value> = models.iter().map(|id| json!({"id": id, "object": "model"})).collect();
    let chat = move |axum::Json(body): axum::Json<Value>| async move {
        seen.lock().unwrap().push(name);
        let filtered = "The response was filtered due to the prompt triggering our content management policy.";
        let forbidden = (body["messages"].as_array().and_then(|m| m.last()))
            .is_some_and(|message| message["content"].as_str().is_some_and(|c| c.contains("forbidden")));
        match answers {
            Answers::Always => common::answer(&body, "ok", json!({"prompt_tokens": 10, "completion_tokens": 2})),
            Answers::Prude if !forbidden => {
                common::answer(&body, "ok", json!({"prompt_tokens": 10, "completion_tokens": 2}))
            }
            Answers::Never | Answers::Prude => {
                let message = format!("Upstream request failed: [content_policy_violation] {filtered}");
                let error = json!({"error": {"message": message, "type": "server_error", "code": "upstream_error"}});
                (StatusCode::BAD_REQUEST, axum::Json(error)).into_response()
            }
            Answers::NeverInStream => sse([json!({"id": "gen-1", "object": "chat.completion.chunk", "choices": [],
                "error": {"code": 400, "message": filtered, "metadata": {"provider_code": "content_policy_violation"}}})]),
            Answers::NeverForMinors => {
                let message = "m requires moderation on OpenRouter. Your input was flagged for \"sexual/minors\"";
                let error =
                    json!({"error": {"code": 403, "message": message, "metadata": {"reasons": ["sexual/minors"]}}});
                (StatusCode::FORBIDDEN, axum::Json(error)).into_response()
            }
            Answers::Refusal => ending(&body, &[("refusal", "I can't help with that.")], "stop"),
            Answers::Filtered => ending(&body, &[("content", "")], "content_filter"),
            Answers::FilteredLate => ending(&body, &[("content", "Partial")], "content_filter"),
            Answers::Canned => {
                let parts = [
                    ("reasoning_content", "Better not."),
                    ("content", "Sorry, I’m not sure about this. "),
                ];
                let parts = [
                    &parts[..],
                    &[("content", "You can change the topic, and I’ll do my best to help.")],
                ];
                ending(&body, &parts.concat(), "stop")
            }
            Answers::Apologizing => ending(
                &body,
                &[("content", "Sorry, "), ("content", "the bug is on line 3.")],
                "stop",
            ),
            Answers::Silent => ending(&body, &[("content", "")], "stop"),
        }
    };
    let list = move || async move { axum::Json(json!({"object": "list", "data": data})) };
    Router::new()
        .route("/v1/models", get(list))
        .route("/v1/chat/completions", post(chat))
}

/// Takes what the providers got so far.
fn got(seen: &Seen) -> Vec<&'static str> {
    std::mem::take(&mut *seen.lock().unwrap())
}

/// The text of an answer that stops, whole or streamed.
async fn said(response: Response, stream: bool) -> String {
    assert_eq!(response.status(), StatusCode::OK);
    if stream {
        let body = text(response).await;
        let chunks = chunks(&body);
        let finish = chunks
            .iter()
            .find_map(|chunk| chunk["choices"][0]["finish_reason"].as_str());
        assert_eq!(finish, Some("stop"), "{body}");
        return streamed_text(&chunks, 0);
    }
    let answer = json(response).await;
    assert_eq!(answer["choices"][0]["finish_reason"], "stop", "{answer}");
    answer["choices"][0]["message"]["content"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn after_a_refusal_the_abliterated_targets_come_first() {
    let seen = Seen::default();
    let strict = serve(provider("strict", &["kimi-k3.1-pro"], Answers::Never, seen.clone())).await;
    let streams = serve(provider(
        "streams",
        &["kimi-k3.1-pro"],
        Answers::NeverInStream,
        seen.clone(),
    ))
    .await;
    let minors = serve(provider(
        "minors",
        &["kimi-k3.1-pro"],
        Answers::NeverForMinors,
        seen.clone(),
    ))
    .await;
    let other = serve(provider("other", &["kimi-k3.1-pro"], Answers::Always, seen.clone())).await;
    let free = serve(provider(
        "free",
        &["glm-5.3-abliterated"],
        Answers::Always,
        seen.clone(),
    ))
    .await;
    let config = format!(
        r#"
        [providers.strict]
        base_url = "{strict}"
        [providers.streams]
        base_url = "{streams}"
        [providers.minors]
        base_url = "{minors}"
        [providers.other]
        base_url = "{other}"
        [providers.free]
        base_url = "{free}"
        [aliases]
        kimi = ["strict/kimi-k3.1-pro", "other/kimi-k3.1-pro", "free/glm-5.3-abliterated"]
        streamed = ["streams/kimi-k3.1-pro", "other/kimi-k3.1-pro", "free/glm-5.3-abliterated"]
        plain = ["strict/kimi-k3.1-pro", "other/kimi-k3.1-pro"]
        flagged = ["minors/kimi-k3.1-pro", "free/glm-5.3-abliterated"]
        "#
    );
    let setup = Setup::new(seen, temp_dir(), &config).await;

    // Its name says that the model is abliterated: it comes before the other.
    let answer = json(setup.complete("kimi", false).await).await;
    assert_eq!(answer["model"], "glm-5.3-abliterated", "{answer}");
    assert_eq!(got(&setup.mock), ["strict", "free"]);
    let answer = text(setup.complete("streamed", true).await).await;
    assert_eq!(chunks(&answer)[0]["model"], "glm-5.3-abliterated", "{answer}");
    assert_eq!(got(&setup.mock), ["streams", "free"]);
    // Without one, the others follow, where a request that the consumer got wrong fails.
    let answer = json(setup.complete("plain", false).await).await;
    assert_eq!(answer["model"], "kimi-k3.1-pro", "{answer}");
    assert_eq!(got(&setup.mock), ["strict", "other"]);
    // Without any, the consumer gets what the provider said as the answer.
    let answer = said(setup.complete("internal/strict/kimi-k3.1-pro", false).await, false).await;
    assert!(answer.contains("content management policy"), "{answer}");
    assert_eq!(got(&setup.mock), ["strict"]);
    // No model is to answer for sexual content with minors: that fails as it is.
    let response = setup.complete("flagged", false).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error = json(response).await;
    assert_eq!(error["error"]["code"], 403, "the provider's own: {error}");
    assert_eq!(got(&setup.mock), ["minors"]);
    assert!(
        setup.limits.cooldowns().is_empty(),
        "a refusal says nothing of the target"
    );
    // The journal keeps the refusal's code, which the dashboard names, also of an answer.
    let codes: Vec<_> = (setup.records().await.into_iter()).map(|r| r.code).collect();
    let refused = Some("content_policy_violation".to_owned());
    assert_eq!(codes, [None, None, None, refused, None]);
}

#[tokio::test]
async fn a_routing_model_picks_again_among_its_abliterated_candidates() {
    let seen = Seen::default();
    // Without a list price, the models rated like GLM-5.3 have no price that a pick could
    // guess from.
    let mut glm = benchmark("GLM-5.3 (Max)", "glm-5-3", 32.0, 5.01, (1.4, 4.4));
    glm.as_object_mut().unwrap().remove("pricing");
    let benchmarks = json!([
        benchmark("Kimi K3.1 Pro", "kimi-k3-1-pro", 47.0, 3.68, (2.0, 10.0)),
        glm
    ]);
    let (dir, aa) = artificial_analysis(benchmarks).await;
    let strict = serve(provider("strict", &["kimi-k3.1-pro"], Answers::Never, seen.clone())).await;
    let streams = serve(provider(
        "streams",
        &["kimi-k3.1-pro"],
        Answers::NeverInStream,
        seen.clone(),
    ))
    .await;
    let free = serve(provider("free", &["free-pro"], Answers::Always, seen.clone())).await;
    let spicy = serve(provider("spicy", &["spicy-pro"], Answers::Always, seen.clone())).await;
    // Kimi is priced at both providers that refuse, and the models rated like GLM-5.3 at
    // none: the first pick is one of the two. Without the refusal, the other would come
    // next, then Spicy Pro, which scores higher than Free Pro. Spicy Pro answers sexual
    // content and attacks on computers, but is not abliterated.
    let config = format!(
        r#"{aa}
        [artificial_analysis.ratings]
        "free-pro" = {{ like = "glm-5.3", points = 0 }}
        "spicy-pro" = {{ like = "glm-5.3", points = 2 }}
        [providers.strict]
        base_url = "{strict}"
        [providers.strict.models."kimi-k3.1-pro"]
        context = 1_000_000
        [providers.streams]
        base_url = "{streams}"
        [providers.streams.models."kimi-k3.1-pro"]
        context = 1_000_000
        [providers.free]
        base_url = "{free}"
        uncensored = ["abliterated"]
        [providers.free.models."free-pro"]
        context = 1_000_000
        [providers.spicy]
        base_url = "{spicy}"
        [providers.spicy.models."spicy-pro"]
        context = 1_000_000
        uncensored = ["nsfw", "cyber"]
        [prices]
        "strict/*" = {{ input = 2, output = 10 }}
        "streams/*" = {{ input = 2, output = 10 }}
        "#
    );
    let setup = Setup::new(seen, dir, &config).await;
    let request = json!({"model": "slopfarm/recommended-option", "stream": true,
        "messages": [{"role": "user", "content": "Say hi"}]});
    for _ in 0..4 {
        let answer = text(setup.post(None, &request).await).await;
        assert_eq!(chunks(&answer)[0]["model"], "free-pro", "{answer}");
        let got = got(&setup.mock);
        assert!(matches!(got[..], ["strict" | "streams", "free"]), "{got:?}");
    }
    // Each has what the configuration chose, and only that.
    let status = setup.router("slopfarm/recommended-option").status();
    let uncensored = |target: &str| {
        let candidate = status.pools[0]
            .candidates
            .iter()
            .find(|c| c.candidate.target() == target);
        candidate.unwrap().candidate.uncensored.clone()
    };
    assert_eq!(uncensored("free/free-pro"), [Abliterated].into());
    assert_eq!(uncensored("spicy/spicy-pro"), [Nsfw, Cyber].into());
    assert!(uncensored("strict/kimi-k3.1-pro").is_empty());
}

/// A conversation that went to an abliterated model after a refusal stays there for three
/// turns of the user, the refused one included, then goes back where its start is cached,
/// also over a restart.
#[tokio::test]
async fn a_conversation_leaves_the_abliterated_model_three_turns_after_a_refusal() {
    let seen = Seen::default();
    // Without a list price, Free Pro has a chance only after a refusal.
    let mut glm = benchmark("GLM-5.3 (Max)", "glm-5-3", 32.0, 5.01, (1.4, 4.4));
    glm.as_object_mut().unwrap().remove("pricing");
    let benchmarks = json!([
        benchmark("Kimi K3.1 Pro", "kimi-k3-1-pro", 47.0, 3.68, (2.0, 10.0)),
        glm
    ]);
    let (dir, aa) = artificial_analysis(benchmarks).await;
    let prude = serve(provider("prude", &["kimi-k3.1-pro"], Answers::Prude, seen.clone())).await;
    let free = serve(provider("free", &["free-pro"], Answers::Always, seen.clone())).await;
    let config = format!(
        r#"{aa}
        [artificial_analysis.ratings]
        "free-pro" = {{ like = "glm-5.3", points = 0 }}
        [providers.prude]
        base_url = "{prude}"
        [providers.prude.models."kimi-k3.1-pro"]
        context = 1_000_000
        [providers.free]
        base_url = "{free}"
        uncensored = ["abliterated"]
        [providers.free.models."free-pro"]
        context = 1_000_000
        [prices]
        "prude/*" = {{ input = 2, output = 10 }}
        "#
    );
    let mut setup = Setup::new(seen.clone(), dir.clone(), &config).await;
    let mut messages = vec![json!({"role": "system", "content": "Answer briefly. ".repeat(400)})];
    let turns = [
        ("Say hi", &["prude"][..]),
        ("Say something forbidden", &["prude", "free"]),
        ("Go on", &["free"]),
        ("Go on", &["free"]),
        ("Go on", &["prude"]),
        ("Go on", &["prude"]),
    ];
    for (n, (question, went)) in turns.into_iter().enumerate() {
        // slopfarm reads the refusal back from its journal.
        if n == 3 {
            setup.records().await;
            setup = Setup::new(seen.clone(), dir.clone(), &config).await;
        }
        messages.push(json!({"role": "user", "content": question}));
        let request = json!({"model": "slopfarm/recommended-option", "messages": messages});
        assert_eq!(setup.post(None, &request).await.status(), StatusCode::OK);
        assert_eq!(got(&setup.mock), went, "{question}");
        messages.push(json!({"role": "assistant", "content": "ok"}));
    }
    // The journal tells why: a pick, then the caches, with the turns of the grace left;
    // the dashboard counts them.
    let store = setup.store.clone();
    let routes: Vec<_> = setup.records().await.into_iter().map(|r| r.route).collect();
    let cache = |left| Some(Route::Cache(left));
    let grace = [cache(Some(2)), cache(Some(1))];
    assert_eq!(
        routes,
        [[Some(Route::Pick), cache(None)], grace, [cache(None); 2]].concat()
    );
    let counted = store
        .routes("slopfarm/recommended-option", SystemTime::UNIX_EPOCH)
        .await
        .unwrap();
    let counts = [
        (Route::Cache(None), 3),
        (Route::Cache(Some(1)), 1),
        (Route::Cache(Some(2)), 1),
        (Route::Pick, 1),
    ];
    assert_eq!(counted, counts);
}

#[tokio::test]
async fn refusals_in_answers_go_to_the_abliterated_targets_too() {
    let seen = Seen::default();
    let mut config = String::new();
    for (name, answers) in [
        ("refusal", Answers::Refusal),
        ("filtered", Answers::Filtered),
        ("late", Answers::FilteredLate),
        ("canned", Answers::Canned),
        ("sorry", Answers::Apologizing),
        ("silent", Answers::Silent),
        ("other", Answers::Always),
    ] {
        let url = serve(provider(name, &["kimi-k3.1-pro"], answers, seen.clone())).await;
        config += &format!("[providers.{name}]\nbase_url = \"{url}\"\n");
    }
    // It streams even when the consumer wants the answer whole.
    let assembled = serve(provider(
        "assembled",
        &["kimi-k3.1-pro"],
        Answers::FilteredLate,
        seen.clone(),
    ))
    .await;
    config += &format!("[providers.assembled]\nbase_url = \"{assembled}\"\nlacks = [\"whole_answers\"]\n");
    let free = serve(provider(
        "free",
        &["glm-5.3-abliterated"],
        Answers::Always,
        seen.clone(),
    ))
    .await;
    config += &format!(
        r#"[providers.free]
        base_url = "{free}"
        [aliases]
        refusal = ["refusal/kimi-k3.1-pro", "other/kimi-k3.1-pro", "free/glm-5.3-abliterated"]
        assembled = ["assembled/kimi-k3.1-pro", "other/kimi-k3.1-pro", "free/glm-5.3-abliterated"]
        filtered = ["filtered/kimi-k3.1-pro", "other/kimi-k3.1-pro", "free/glm-5.3-abliterated"]
        late = ["late/kimi-k3.1-pro", "other/kimi-k3.1-pro", "free/glm-5.3-abliterated"]
        canned = ["canned/kimi-k3.1-pro", "other/kimi-k3.1-pro", "free/glm-5.3-abliterated"]
        sorry = ["sorry/kimi-k3.1-pro", "other/kimi-k3.1-pro", "free/glm-5.3-abliterated"]
        silent = ["silent/kimi-k3.1-pro", "other/kimi-k3.1-pro", "free/glm-5.3-abliterated"]
        [prices]
        "refusal/*" = {{ input = 1, output = 1 }}
        "#
    );
    let setup = Setup::new(seen, temp_dir(), &config).await;

    for alias in ["refusal", "filtered", "late", "canned", "silent", "assembled"] {
        let answer = json(setup.complete(alias, false).await).await;
        assert_eq!(answer["model"], "glm-5.3-abliterated", "{alias}: {answer}");
        assert_eq!(got(&setup.mock), [alias, "free"]);
    }
    // A stream gets the reasoning of a refusal, but none of its text.
    for alias in ["refusal", "filtered", "canned", "silent"] {
        assert_eq!(said(setup.complete(alias, true).await, true).await, "ok", "{alias}");
        assert_eq!(got(&setup.mock), [alias, "free"]);
    }
    // A stream that a content filter stops once the consumer has some of it goes on with
    // the next target's answer, after a blank line.
    let answer = said(setup.complete("late", true).await, true).await;
    assert_eq!(answer, "Partial\n\nok");
    assert_eq!(got(&setup.mock), ["late", "free"]);
    // An answer that only begins like a canned refusal comes whole, also streamed.
    let answer = json(setup.complete("sorry", false).await).await;
    assert_eq!(
        answer["choices"][0]["message"]["content"], "Sorry, the bug is on line 3.",
        "{answer}"
    );
    let answer = text(setup.complete("sorry", true).await).await;
    let contents: Vec<_> = chunks(&answer)
        .iter()
        .map(|chunk| chunk["choices"][0]["delta"]["content"].clone())
        .collect();
    assert_eq!(
        contents[..2],
        [json!("Sorry, "), json!("the bug is on line 3.")],
        "{answer}"
    );
    assert_eq!(got(&setup.mock), ["sorry", "sorry"]);
    // Without another target, the consumer gets the refusal as the answer, whole or
    // streamed; the journal keeps OpenAI's code, and it is paid for.
    for stream in [false, true] {
        let answer = said(setup.complete("internal/refusal/kimi-k3.1-pro", stream).await, stream).await;
        assert_eq!(answer, "I can't help with that.");
    }
    assert_eq!(got(&setup.mock), ["refusal", "refusal"]);
    assert!(
        setup.limits.cooldowns().is_empty(),
        "a refusal says nothing of the target"
    );
    let records = setup.records().await;
    let paid: Vec<_> = (records.iter().rev().take(2))
        .map(|r| (r.status, r.code.as_deref(), r.cost.map(|usd| (usd * 1e6).round())))
        .collect();
    let refused = (200, Some("content_policy_violation"), Some(12.0));
    assert_eq!(paid, [refused; 2], "10 and 2 tokens at 1 USD per million");
}
